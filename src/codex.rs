use crate::attach::Attachment;
use crate::gate::RateLimits;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

/// Conservative argv limit; Windows command lines are ~32K characters.
pub const MAX_MESSAGE_CHARS: usize = 20_000;

/// How long `codex queue` may take before the insertion is treated as unknown.
pub const QUEUE_TIMEOUT: Duration = Duration::from_secs(60);

use crate::platform;

/// Resolve the real Codex executable through the platform layer.
pub fn resolve_codex() -> Result<PathBuf> {
    platform::current().codex_executable()
}

fn codex_command() -> Result<Command> {
    let mut c = Command::new(platform::current().codex_executable()?);
    platform::hide_console(&mut c);
    // The queued turn and the read-only calls must use the app's login, not an
    // accidental API-key environment variable.
    c.env_remove("OPENAI_API_KEY");
    c.env_remove("CODEX_API_KEY");
    Ok(c)
}

pub fn codex_version() -> Result<String> {
    let out = codex_command()?
        .arg("--version")
        .output()
        .context("run `codex --version`")?;
    let mut s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        s = String::from_utf8_lossy(&out.stderr).trim().to_string();
    }
    Ok(s.lines().last().unwrap_or("").to_string())
}

/// Check whether the resolved CLI actually supports `codex queue`.
pub fn supports_queue() -> Result<bool> {
    let mut cmd = codex_command()?;
    cmd.args(["queue", "--help"]);
    let out = match run_with_timeout(cmd, Duration::from_secs(10))
        .context("run `codex queue --help`")?
    {
        Some(out) => out,
        None => bail!("`codex queue --help` timed out"),
    };
    if !out.status.success() {
        return Ok(false);
    }
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(is_queue_help(&text))
}

fn is_queue_help(text: &str) -> bool {
    text.contains("Usage: codex queue")
        || (text.contains("--thread") && text.contains("--message"))
}

/// Process presence, delegated to the platform layer.
pub fn app_running() -> bool {
    platform::current().app_running()
}

#[derive(Debug, Clone)]
pub struct ThreadSummary {
    pub id: String,
    pub name: Option<String>,
    /// Single-line first-message preview, retained only when the thread has no title.
    pub preview: Option<String>,
    pub source: Option<String>,
    pub thread_source: Option<String>,
    pub updated_at: Option<i64>,
    pub recency_at: Option<i64>,
    pub cwd: Option<String>,
}

impl ThreadSummary {
    pub(crate) fn from_list_entry(t: &Value) -> Option<Self> {
        let id = t["id"].as_str().filter(|id| !id.is_empty())?;
        let name = t["name"].as_str().map(str::trim).filter(|s| !s.is_empty());
        let preview = if name.is_none() {
            t["preview"].as_str()
                .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
                .filter(|s| !s.is_empty())
        } else {
            None
        };
        Some(Self {
            id: id.to_owned(),
            name: name.map(str::to_owned),
            preview,
            source: value_to_str(t.get("source")),
            thread_source: value_to_str(t.get("threadSource")),
            updated_at: t.get("updatedAt").and_then(Value::as_i64),
            recency_at: t.get("recencyAt").and_then(Value::as_i64),
            cwd: t.get("cwd").and_then(Value::as_str).map(str::to_owned),
        })
    }

    pub fn display_title(&self) -> Option<&str> {
        self.name.as_deref().or(self.preview.as_deref())
    }
}

#[derive(Debug, Clone)]
pub struct QueueOutput {
    pub stdout: String,
    pub item_id: Option<String>,
}

/// Why an insertion did not end in a clean "queued".
#[derive(Debug)]
pub enum QueueError {
    /// The CLI could not start or reported failure (nonzero exit).
    Failed(String),
    /// The CLI did not finish in time and was killed. It may or may not have
    /// queued the message, so the schedule becomes `unknown` and is not retried.
    TimedOut(String),
}

impl std::fmt::Display for QueueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(m) | Self::TimedOut(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for QueueError {}

/// The stable delivery path: the documented `codex queue` command.
/// No `--resume`, `--remote`, or `-c`; the prompt is ordinary user input.
/// Schedules with embedded images use [`queue_with_images`] instead.
pub fn queue_message(thread: &str, message: &str) -> std::result::Result<QueueOutput, QueueError> {
    if message.chars().count() > MAX_MESSAGE_CHARS {
        return Err(QueueError::Failed(format!(
            "message is {} characters; the queue argv limit is {}",
            message.chars().count(),
            MAX_MESSAGE_CHARS
        )));
    }
    let mut cmd = codex_command().map_err(|e| QueueError::Failed(format!("{e:#}")))?;
    cmd.args(["queue", "--thread", thread, "--message", message]);
    let out = match run_with_timeout(cmd, QUEUE_TIMEOUT) {
        Ok(Some(out)) => out,
        Ok(None) => {
            return Err(QueueError::TimedOut(format!(
                "`codex queue` did not finish within {} s and was stopped; it may or may not have \
                 queued the message. Not retried: check the chat in Codex.",
                QUEUE_TIMEOUT.as_secs()
            )))
        }
        Err(e) => return Err(QueueError::Failed(format!("could not run `codex queue`: {e}"))),
    };
    if !out.status.success() {
        return Err(QueueError::Failed(format!(
            "codex queue failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let item_id = parse_item_id(&stdout);
    Ok(QueueOutput { stdout, item_id })
}

/// Delivery for a prompt with images: the app-server's `thread/queue/add`, an
/// **experimental** Codex API (opted in per connection). It queues one ordinary
/// user message (text plus embedded images) exactly as `codex queue` queues text;
/// it never starts a turn. A timeout counts as "maybe queued", as for `codex queue`.
pub fn queue_with_images(
    thread: &str,
    text: &str,
    images: &[(&str, &[u8])],
) -> std::result::Result<QueueOutput, QueueError> {
    let mut app = AppServer::start_with(true).map_err(|e| QueueError::Failed(format!("{e:#}")))?;
    let params = json!({
        "threadId": thread,
        "clientUserMessageId": uuid::Uuid::new_v4().to_string(),
        "input": queue_input(text, images),
    });
    let v = app.request_outcome("thread/queue/add", params, QUEUE_TIMEOUT).map_err(|e| match e {
        QueueError::Failed(m) => QueueError::Failed(format!(
            "{m} (images need Codex's experimental thread/queue/add; update the Codex CLI if it is missing)"
        )),
        t => t,
    })?;
    let item_id = v
        .get("queuedSubmission")
        .and_then(|q| q.get("id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok(QueueOutput {
        stdout: format!("thread/queue/add: queued {}", item_id.as_deref().unwrap_or("(no id)")),
        item_id,
    })
}

fn queue_input(text: &str, images: &[(&str, &[u8])]) -> Value {
    let mut input = vec![json!({ "type": "text", "text": text, "text_elements": [] })];
    for (mime, data) in images {
        input.push(json!({ "type": "image", "url": crate::attach::data_url(mime, data) }));
    }
    Value::Array(input)
}

/// Whether this Codex offers `thread/queue/add`, checked with a read-only
/// `thread/queue/list` on the given thread. Used before accepting images.
pub fn ensure_image_queue_supported(thread: &str) -> Result<()> {
    let mut app = AppServer::start_with(true)?;
    match app.request_outcome("thread/queue/list", json!({ "threadId": thread }), Duration::from_secs(30)) {
        Ok(_) => Ok(()),
        Err(QueueError::Failed(detail)) => Err(ImageQueueUnsupported(detail).into()),
        Err(QueueError::TimedOut(m)) => Err(anyhow!(m).context("Codex didn't answer the check for image support")),
    }
}

/// Codex answered, but refused the experimental queue API that images need
/// (typically a Codex CLI without it). The GUI shows its own message for this.
#[derive(Debug)]
pub struct ImageQueueUnsupported(pub String);

impl std::fmt::Display for ImageQueueUnsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "this Codex CLI doesn't offer the experimental queue API (thread/queue/*) needed for images: {}",
            self.0
        )
    }
}

impl std::error::Error for ImageQueueUnsupported {}

/// The "Queued message <id>" line is not a documented contract: use it when
/// present, never fail when it is missing (exit status decides success).
fn parse_item_id(stdout: &str) -> Option<String> {
    stdout
        .split("Queued message ")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .map(str::to_owned)
}

/// Run a command, collecting stdout/stderr, and kill it after `timeout`.
/// Returns `Ok(None)` on timeout.
fn run_with_timeout(mut cmd: Command, timeout: Duration) -> std::io::Result<Option<Output>> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    // Drain both pipes on threads so a chatty child can't block on a full pipe.
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out_t = drain(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err_t = drain(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(Output {
                status,
                stdout: out_t.join().unwrap_or_default(),
                stderr: err_t.join().unwrap_or_default(),
            }));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

type AppServerWrite = (Vec<u8>, mpsc::SyncSender<std::io::Result<()>>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct FinishedTurn {
    thread_id: String,
    turn_id: String,
    status: String,
}

const MAX_BUFFERED_FINISHED_TURNS: usize = 64;

fn record_turn_completed(buf: &mut Vec<FinishedTurn>, value: &Value) {
    if value.get("method").and_then(Value::as_str) != Some("turn/completed") {
        return;
    }
    let event = &value["params"];
    if let (Some(thread), Some(turn), Some(status)) = (
        event["threadId"].as_str(),
        event["turn"]["id"].as_str(),
        event["turn"]["status"].as_str(),
    ) {
        if buf.len() >= MAX_BUFFERED_FINISHED_TURNS {
            buf.remove(0);
        }
        buf.push(FinishedTurn {
            thread_id: thread.to_owned(),
            turn_id: turn.to_owned(),
            status: status.to_owned(),
        });
    }
}

fn take_finished_turn(buf: &mut Vec<FinishedTurn>, thread: &str, turn: &str) -> Option<FinishedTurn> {
    let idx = buf
        .iter()
        .position(|e| e.thread_id == thread && e.turn_id == turn)?;
    Some(buf.remove(idx))
}

/// A plain `codex app-server` child: one JSON-RPC message per line.
fn read_json_lines(stdout: impl Read, tx: mpsc::Sender<Value>) {
    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(&line) {
            if tx.send(v).is_err() {
                break;
            }
        }
    }
}

fn is_response(v: &Value, id: u64) -> bool {
    v.get("id").and_then(Value::as_u64) == Some(id) && v.get("method").is_none()
}

/// How waiting for one reply ended, when it did not bring the reply.
#[derive(Debug)]
enum Reply {
    Timeout,
    Closed(String),
    Error(String),
}

impl Reply {
    fn into_queue_error(self, method: &str) -> QueueError {
        match self {
            Reply::Timeout => {
                QueueError::TimedOut(format!("app-server request timed out ({method})"))
            }
            Reply::Closed(m) => QueueError::TimedOut(m),
            Reply::Error(m) => QueueError::Failed(m),
        }
    }
}

/// A connection to Codex via its public app-server protocol: JSON lines to a
/// `codex app-server` child.
pub struct AppServer {
    child: Child,
    writer: Option<mpsc::Sender<AppServerWrite>>,
    rx: Receiver<Value>,
    next_id: u64,
    finished_turns: Vec<FinishedTurn>,
}

impl AppServer {
    pub fn start() -> Result<Self> {
        Self::start_in(false, None)
    }

    /// `experimental`: opt in to Codex's experimental app-server methods
    /// (`capabilities.experimentalApi`), needed for `thread/queue/add` and
    /// new-session discovery/modes.
    fn start_with(experimental: bool) -> Result<Self> {
        Self::start_in(experimental, None)
    }

    fn start_in(experimental: bool, cwd: Option<&str>) -> Result<Self> {
        let mut s = Self::spawn(cwd)?;
        let startup_timeout = Duration::from_secs(30);
        let id = s.send_initialize(experimental, startup_timeout)?;
        s.await_reply(id, "initialize", Instant::now() + startup_timeout)
            .map_err(|e| anyhow::Error::new(e.into_queue_error("initialize")))
            .context("initialize app-server")?;
        s.send_initialized(startup_timeout)?;
        Ok(s)
    }

    fn send_initialize(&mut self, experimental: bool, timeout: Duration) -> Result<u64> {
        let mut init = json!({
            "clientInfo": {
                "name": "auto-resume",
                "title": "auto-resume",
                "version": env!("CARGO_PKG_VERSION")
            }
        });
        if experimental {
            init["capabilities"] = json!({ "experimentalApi": true });
        }
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":"initialize","params":init}), timeout)
            .context("initialize app-server")?;
        Ok(id)
    }

    fn send_initialized(&self, timeout: Duration) -> Result<()> {
        self.send(json!({"jsonrpc":"2.0","method":"initialized","params":{}}), timeout)
    }

    /// Start `codex app-server` and its reader and writer threads. Nothing is sent yet.
    fn spawn(cwd: Option<&str>) -> Result<Self> {
        let mut cmd = codex_command()?;
        cmd.arg("app-server");
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(dir) = cwd.filter(|d| !d.trim().is_empty()) {
            if Path::new(dir).is_dir() {
                cmd.current_dir(dir);
            }
        }
        let mut child = cmd.spawn().context("spawn `codex app-server`")?;
        let mut stdin = child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?;
        let (writer, writes) = mpsc::channel::<AppServerWrite>();
        std::thread::spawn(move || {
            for (line, sent) in writes {
                let result = stdin.write_all(&line).and_then(|()| stdin.flush());
                let failed = result.is_err();
                let _ = sent.send(result);
                if failed {
                    break;
                }
            }
        });
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || read_json_lines(stdout, tx));
        Ok(Self {
            child,
            writer: Some(writer),
            rx,
            next_id: 1,
            finished_turns: Vec::new(),
        })
    }

    fn send(&self, value: Value, timeout: Duration) -> Result<()> {
        let mut bytes = serde_json::to_vec(&value)?;
        bytes.push(b'\n');
        let (sent, result) = mpsc::sync_channel(1);
        self.writer
            .as_ref()
            .context("app-server input closed")?
            .send((bytes, sent))
            .map_err(|_| anyhow!("app-server input closed"))?;
        result
            .recv_timeout(timeout)
            .context("app-server did not confirm input")??;
        Ok(())
    }

    fn request(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        self.request_outcome(method, params, timeout)
            .map_err(anyhow::Error::new)
    }

    /// Like `request`, but tells a timeout (the server may or may not have acted)
    /// apart from a failure (it reported an error or never got the request).
    fn request_outcome(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> std::result::Result<Value, QueueError> {
        let id = self.next_id;
        self.next_id += 1;
        let deadline = Instant::now() + timeout;
        self.send(
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
            timeout,
        )
        .map_err(|e| {
            QueueError::TimedOut(format!("app-server input unconfirmed ({method}): {e:#}"))
        })?;
        self.await_reply(id, method, deadline)
            .map_err(|e| e.into_queue_error(method))
    }

    /// Wait for the reply to request `id` until `deadline`, handling events meanwhile.
    fn await_reply(
        &mut self,
        id: u64,
        method: &str,
        deadline: Instant,
    ) -> std::result::Result<Value, Reply> {
        loop {
            let remain = deadline.saturating_duration_since(Instant::now());
            if remain.is_zero() {
                return Err(Reply::Timeout);
            }
            let v = match self.rx.recv_timeout(remain) {
                Ok(v) => v,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(e) => return Err(Reply::Closed(format!("app-server disconnected after {method}: {e}"))),
            };
            if is_response(&v, id) {
                if let Some(err) = v.get("error") {
                    return Err(Reply::Error(format!(
                        "app-server error: {}",
                        err.get("message").and_then(Value::as_str).unwrap_or("unknown")
                    )));
                }
                return Ok(v.get("result").cloned().unwrap_or(Value::Null));
            }
            self.handle_event(&v);
        }
    }

    fn handle_event(&mut self, value: &Value) {
        if value.get("method").and_then(Value::as_str) == Some("turn/completed") {
            record_turn_completed(&mut self.finished_turns, value);
        } else if value.get("method").is_some() && value.get("id").is_some() {
            let _ = self.send(
                json!({
                    "jsonrpc": "2.0",
                    "id": value["id"],
                    "error": {
                        "code": -32601,
                        "message": "This unattended client cannot answer interactive requests"
                    }
                }),
                Duration::from_secs(1),
            );
        }
    }

    fn wait_for_turn(
        &mut self,
        thread: &str,
        turn: &str,
        deadline: Instant,
    ) -> Option<FinishedTurn> {
        loop {
            if let Some(event) = take_finished_turn(&mut self.finished_turns, thread, turn) {
                return Some(event);
            }
            let remaining = deadline.checked_duration_since(Instant::now())?;
            let value = self.rx.recv_timeout(remaining).ok()?;
            self.handle_event(&value);
        }
    }

    fn list_pages<T: serde::de::DeserializeOwned>(
        &mut self,
        method: &str,
        mut params: Value,
    ) -> Result<Vec<T>> {
        let mut all = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let deadline = Instant::now() + QUEUE_TIMEOUT;
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .context("Codex catalog request timed out")?;
            let v = self.request(method, params.clone(), remaining)?;
            all.extend(serde_json::from_value::<Vec<T>>(v["data"].clone())?);
            let Some(cursor) = v["nextCursor"].as_str().filter(|s| !s.is_empty()) else {
                return Ok(all);
            };
            if !seen.insert(cursor.to_owned()) {
                bail!("Codex returned a repeated pagination cursor");
            }
            params["cursor"] = json!(cursor);
        }
    }

    fn plan_preset(&mut self) -> Result<Value> {
        let response = self.request("collaborationMode/list", json!({}), QUEUE_TIMEOUT)?;
        response["data"]
            .as_array()
            .and_then(|data| data.iter().find(|entry| entry["mode"] == "plan"))
            .cloned()
            .context("Plan mode is unavailable in this Codex CLI.")
    }

    fn require_goals(&mut self) -> Result<()> {
        let features: Vec<Value> = self.list_pages("experimentalFeature/list", json!({}))?;
        if !features
            .iter()
            .any(|feature| feature["name"] == "goals" && feature["enabled"] == true)
        {
            bail!("Goals are unavailable or disabled in this Codex CLI.");
        }
        Ok(())
    }

    /// Read-only `model/list` (stable): visible OpenAI models and their supported
    /// reasoning effort options for the New Session picker.
    pub fn models(&mut self) -> Result<Vec<ModelInfo>> {
        let mut pages = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = std::collections::HashSet::new();
        for _ in 0..50 {
            let mut params = json!({
                "includeHidden": false,
                "modelProvider": "openai",
            });
            if let Some(c) = &cursor {
                params["cursor"] = json!(c);
            }
            let v = self.request("model/list", params, Duration::from_secs(30))?;
            let next = v
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            pages.push(v);
            match next {
                Some(c) if seen.insert(c.clone()) => cursor = Some(c),
                Some(_) => bail!("Codex returned a repeated model pagination cursor"),
                None => break,
            }
        }
        parse_models(&pages)
    }

    /// Read-only `config/read` (stable): effective default model and reasoning effort
    /// configured in Codex for `cwd` (matches Codex Desktop's New Session selector).
    pub fn config_model_defaults(&mut self, cwd: Option<&str>) -> Result<(Option<String>, Option<String>)> {
        let mut params = json!({ "includeLayers": false });
        if let Some(dir) = cwd.filter(|d| !d.trim().is_empty()) {
            params["cwd"] = json!(dir);
        }
        let v = self.request("config/read", params, Duration::from_secs(30))?;
        Ok(parse_config_model_defaults(&v))
    }

    /// Read-only `thread/goal/get`: the chat's goal status as Codex names it
    /// (`active`, `paused`, `blocked`, `usageLimited`, `budgetLimited`, `complete`),
    /// or None when the chat has no goal.
    pub fn thread_goal_status(&mut self, thread: &str) -> Result<Option<String>> {
        let v = self.request("thread/goal/get", json!({ "threadId": thread }), Duration::from_secs(30))?;
        Ok(goal_status(&v))
    }

    /// `thread/goal/set` to `active`, with `origin: automatic`. A `user` origin makes
    /// Codex first write a "user changed the goal" entry into the chat's history, and
    /// this app-server doesn't have the chat loaded: it would need the history's writer
    /// lock, which the desktop app holds while the chat is open ("already has an active
    /// writer"), and the goal would stay stopped. `automatic` only updates the goal.
    fn activate_thread_goal(&mut self, thread: &str) -> Result<Option<String>> {
        let v = self.request(
            "thread/goal/set",
            json!({ "threadId": thread, "origin": "automatic", "status": "active" }),
            Duration::from_secs(30),
        )?;
        Ok(goal_status(&v))
    }

    pub fn account_type(&mut self) -> Result<String> {
        let v = self.request("account/read", json!({}), Duration::from_secs(30))?;
        Ok(v.get("account")
            .and_then(|a| a.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string())
    }

    pub fn limits(&mut self) -> Result<RateLimits> {
        let v = self.request("account/rateLimits/read", json!({}), Duration::from_secs(30))?;
        RateLimits::from_value(&v)
    }

    /// Read-only `skills/list` (stable): the enabled skills Codex offers for a chat's
    /// folder. Without a folder, only skills that don't depend on one (user, system,
    /// admin); never repo skills from auto-resume's own working folder. `reload` re-scans
    /// skills from disk instead of using Codex's cache (newly installed skills show up).
    pub fn skills_list(&mut self, cwd: Option<&str>, reload: bool) -> Result<Vec<Skill>> {
        let mut params = match cwd {
            Some(c) => json!({ "cwds": [c] }),
            None => json!({}),
        };
        if reload {
            params["forceReload"] = json!(true);
        }
        let v = self.request("skills/list", params, Duration::from_secs(30))?;
        parse_skills(&v, cwd.is_none())
    }

    /// Read-only `mcpServerStatus/list` (stable): configured MCP servers, their
    /// tools, and resources for the panel's `/mcp` reference picker.
    pub fn mcp_servers(&mut self) -> Result<Vec<McpServer>> {
        let mut pages = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = std::collections::HashSet::new();
        // One deadline for the whole list, so a stalled server can't hold the picker.
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        for page in 0.. {
            if page == MCP_MAX_PAGES {
                bail!("Codex returned more than {MCP_MAX_PAGES} pages of MCP servers");
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                bail!("listing MCP servers timed out");
            }
            let mut params = json!({ "detail": "full" });
            if let Some(c) = &cursor {
                params["cursor"] = json!(c);
            }
            let v = self.request("mcpServerStatus/list", params, left.min(Duration::from_secs(30)))?;
            let next = v
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            pages.push(v);
            match next {
                Some(c) if seen.insert(c.clone()) => cursor = Some(c),
                Some(_) => bail!("Codex returned a repeated MCP pagination cursor"),
                None => break,
            }
        }
        parse_mcp_servers(&pages)
    }

    /// Read-only `thread/list`. `source_kinds = None` uses the server default.
    pub fn thread_list(&mut self, source_kinds: Option<&[String]>) -> Result<Vec<ThreadSummary>> {
        let mut params = json!({
            "limit": 100,
            "sortKey": "updated_at",
            "sortDirection": "desc",
            "archived": false
        });
        if let Some(kinds) = source_kinds {
            params["sourceKinds"] = json!(kinds);
        }
        Ok(self.thread_page(params)?.0)
    }

    /// Every chat, archived ones too, up to `max_pages` pages of 100 each per kind.
    pub fn thread_list_all(&mut self, max_pages: usize) -> Result<Vec<ThreadSummary>> {
        let mut out = Vec::new();
        for archived in [false, true] {
            let mut params = json!({
                "limit": 100,
                "sortKey": "updated_at",
                "sortDirection": "desc",
                "archived": archived
            });
            let mut seen = std::collections::HashSet::new();
            for _ in 0..max_pages {
                let (page, next) = self.thread_page(params.clone())?;
                out.extend(page);
                match next {
                    Some(cursor) if seen.insert(cursor.clone()) => params["cursor"] = json!(cursor),
                    _ => break,
                }
            }
        }
        Ok(out)
    }

    fn thread_page(&mut self, params: Value) -> Result<(Vec<ThreadSummary>, Option<String>)> {
        let v = self.request("thread/list", params, Duration::from_secs(30))?;
        let next = v["nextCursor"].as_str().filter(|s| !s.is_empty()).map(str::to_owned);
        let arr = v
            .get("data")
            .or_else(|| v.get("items"))
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("thread/list returned no data array"))?;
        let out = arr.iter().filter_map(ThreadSummary::from_list_entry).collect();
        Ok((out, next))
    }
}

/// One enabled skill, as `skills/list` describes it. auto-resume never opens `path`:
/// it is shown, and written into a prompt as `[$name](path)` when two skills share
/// a name.
#[derive(Debug, Clone, PartialEq)]
pub struct Skill {
    pub name: String,
    pub display_name: Option<String>,
    pub description: String,
    pub path: String,
    pub scope: String,
}

/// An MCP resource advertised by a configured server.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct McpResource {
    pub name: String,
    pub uri: String,
}

/// One configured MCP server, as `mcpServerStatus/list` describes it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct McpServer {
    pub name: String,
    pub runtime_status: Option<String>,
    pub auth_status: String,
    pub tools: Vec<String>,
    pub resources: Vec<McpResource>,
    /// True for Codex's built-in connector suite (`codex_apps`), so the picker
    /// keeps user-configured MCP servers first and groups built-ins separately.
    pub builtin: bool,
}

/// Read-only MCP inventory for a workspace folder (stable `mcpServerStatus/list`).
pub fn list_mcp(cwd: Option<&str>) -> Result<Vec<McpServer>> {
    let mut app = AppServer::start_in(false, cwd)?;
    app.mcp_servers()
}

/// Pages of `mcpServerStatus/list` read before giving up (a list never needs this many).
const MCP_MAX_PAGES: usize = 50;

fn is_hidden_internal_mcp(name: &str, plugin_id: Option<&str>) -> bool {
    matches!(name, "codex_app" | "cua_repl" | "node_repl")
        || plugin_id.is_some_and(|p| p.ends_with("@openai-bundled"))
}

fn is_opaque_connector_resource(name: &str, uri: &str) -> bool {
    name.starts_with("plugin_connector_1p_") || uri.starts_with("plugin://plugin_connector_1p_")
}

fn parse_mcp_servers(pages: &[Value]) -> Result<Vec<McpServer>> {
    let mut out: Vec<McpServer> = Vec::new();
    for page in pages {
        let entries = page
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("mcpServerStatus/list returned no data array"))?;
        for s in entries {
            let Some(name) = s.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()) else {
                continue;
            };
            let plugin_id = s.get("pluginId").and_then(Value::as_str);
            if is_hidden_internal_mcp(name, plugin_id) {
                continue;
            }
            if out.iter().any(|existing| existing.name == name) {
                continue;
            }
            let runtime_status = s
                .get("runtimeStatus")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let auth_status = s
                .get("authStatus")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let mut tools: Vec<String> = s
                .get("tools")
                .and_then(Value::as_object)
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();
            tools.sort();
            let mut resources: Vec<McpResource> = s
                .get("resources")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|r| {
                    let rname = r.get("name").and_then(Value::as_str)?;
                    let uri = r.get("uri").and_then(Value::as_str)?;
                    if is_opaque_connector_resource(rname, uri) {
                        return None;
                    }
                    Some(McpResource {
                        name: rname.to_string(),
                        uri: uri.to_string(),
                    })
                })
                .collect();
            resources.sort_by(|a, b| a.name.cmp(&b.name).then(a.uri.cmp(&b.uri)));
            let builtin = name == "codex_apps";
            out.push(McpServer {
                name: name.to_string(),
                runtime_status,
                auth_status,
                tools,
                resources,
                builtin,
            });
        }
    }
    out.sort_by(|a, b| a.builtin.cmp(&b.builtin).then(a.name.cmp(&b.name)));
    Ok(out)
}

fn parse_skills(v: &Value, no_cwd: bool) -> Result<Vec<Skill>> {
    let entries = v
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("skills/list returned no data array"))?;
    let str_of = |x: &Value, k: &str| x.get(k).and_then(Value::as_str).map(str::to_owned);
    let mut out: Vec<Skill> = Vec::new();
    for entry in entries {
        for s in entry.get("skills").and_then(Value::as_array).into_iter().flatten() {
            let (Some(name), Some(path)) = (str_of(s, "name"), str_of(s, "path")) else { continue };
            if s.get("enabled").and_then(Value::as_bool) != Some(true) {
                continue;
            }
            let scope = str_of(s, "scope").unwrap_or_default();
            if no_cwd && scope == "repo" {
                continue;
            }
            if out.iter().any(|o| o.path == path) {
                continue; // the same skill listed for two folders
            }
            let iface = s.get("interface");
            let description = iface
                .and_then(|i| str_of(i, "shortDescription"))
                .or_else(|| str_of(s, "shortDescription"))
                .or_else(|| str_of(s, "description"))
                .unwrap_or_default();
            out.push(Skill {
                name,
                display_name: iface.and_then(|i| str_of(i, "displayName")),
                description,
                path,
                scope,
            });
        }
    }
    Ok(out)
}

/// The goal status Codex sets when a goal stops at the usage limit.
pub const GOAL_USAGE_LIMITED: &str = "usageLimited";

/// What [`resume_usage_limited_goal`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalResume {
    /// The chat has no goal.
    NoGoal,
    /// The goal is in another state (paused or blocked by the user or the agent,
    /// complete, ...): left as it is.
    Left(String),
    /// The goal was usage-limited and is active again.
    Resumed,
}

impl std::fmt::Display for GoalResume {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoGoal => f.write_str("no goal"),
            Self::Left(status) => write!(f, "goal left {status}"),
            Self::Resumed => f.write_str("goal resumed"),
        }
    }
}

/// Set the chat's goal back to active if, and only if, Codex stopped it at the
/// usage limit. Only that state: a goal the user paused or the agent marked
/// blocked stays as it is.
pub fn resume_usage_limited_goal(thread: &str) -> Result<GoalResume> {
    let mut app = AppServer::start()?;
    match app.thread_goal_status(thread)? {
        None => Ok(GoalResume::NoGoal),
        Some(status) if status != GOAL_USAGE_LIMITED => Ok(GoalResume::Left(status)),
        Some(_) => match app.activate_thread_goal(thread)? {
            Some(status) if status == "active" => Ok(GoalResume::Resumed),
            other => bail!("Codex left the goal {}", other.as_deref().unwrap_or("unknown")),
        },
    }
}

/// `goal.status` of a `thread/goal/get` or `thread/goal/set` result.
fn goal_status(v: &Value) -> Option<String> {
    v.get("goal")?.get("status")?.as_str().map(str::to_owned)
}

fn value_to_str(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Object(_)) => v.and_then(|x| serde_json::to_string(x).ok()),
        _ => None,
    }
}

impl Drop for AppServer {
    fn drop(&mut self) {
        self.writer = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One reasoning effort choice advertised by a Codex model.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReasoningEffortOption {
    pub value: String,
    pub description: String,
}

/// One visible Codex model returned by `model/list`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelInfo {
    pub model: String,
    pub display_name: String,
    pub description: String,
    pub is_default: bool,
    pub default_reasoning_effort: String,
    pub supported_reasoning_efforts: Vec<ReasoningEffortOption>,
}

/// Read-only list of visible OpenAI models from Codex (stable `model/list`).
pub fn list_models() -> Result<Vec<ModelInfo>> {
    AppServer::start()?.models()
}

pub fn merge_model_defaults(
    cfg_model: Option<String>,
    cfg_effort: Option<String>,
    models: &[ModelInfo],
) -> (Option<String>, Option<String>) {
    let matched = cfg_model
        .as_deref()
        .and_then(|slug| models.iter().find(|m| m.model == slug))
        .or_else(|| models.iter().find(|m| m.is_default))
        .or_else(|| models.first());
    let model = cfg_model.or_else(|| matched.map(|m| m.model.clone()));
    let effort = cfg_effort.or_else(|| {
        matched
            .map(|m| m.default_reasoning_effort.clone())
            .filter(|s| !s.is_empty())
    });
    (model, effort)
}

fn parse_config_model_defaults(v: &Value) -> (Option<String>, Option<String>) {
    let cfg = v.get("config").unwrap_or(v);
    let clean = |k: &str| {
        cfg.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    (clean("model"), clean("model_reasoning_effort"))
}

fn parse_models(pages: &[Value]) -> Result<Vec<ModelInfo>> {
    let mut out = Vec::new();
    for page in pages {
        let entries = page
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("model/list returned no data array"))?;
        for m in entries {
            if m.get("hidden").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let Some(slug) = m.get("model").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                continue;
            };
            if out.iter().any(|existing: &ModelInfo| existing.model == slug) {
                continue;
            }
            let display_name = m
                .get("displayName")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(slug)
                .to_string();
            let description = m
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let is_default = m.get("isDefault").and_then(Value::as_bool).unwrap_or(false);
            let default_reasoning_effort = m
                .get("defaultReasoningEffort")
                .and_then(Value::as_str)
                .unwrap_or("medium")
                .to_string();
            let supported_reasoning_efforts = m
                .get("supportedReasoningEfforts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|opt| {
                    let value = opt.get("reasoningEffort").and_then(Value::as_str)?;
                    if value.is_empty() {
                        return None;
                    }
                    let description = opt
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    Some(ReasoningEffortOption {
                        value: value.to_string(),
                        description,
                    })
                })
                .collect();
            out.push(ModelInfo {
                model: slug.to_string(),
                display_name,
                description,
                is_default,
                default_reasoning_effort,
                supported_reasoning_efforts,
            });
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub roots: Vec<ProjectRoot>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ProjectRoot {
    pub path: String,
}

/// Registered Codex Desktop projects (experimental read-only `project/list`).
pub fn list_projects() -> Result<Vec<Project>> {
    AppServer::start_with(true)?.list_pages("project/list", json!({}))
}

/// Shown when a new session's folder is not one of Codex's projects.
pub const NOT_A_PROJECT: &str =
    "Choose a Codex project folder. To use another folder, add it as a project in Codex first.";

fn same_workspace(a: &str, b: &str) -> bool {
    let trim = |s: &str| {
        let t = s.trim_end_matches(['/', '\\']);
        if t.is_empty() { s.to_owned() } else { t.to_owned() }
    };
    let (a, b) = (trim(&normalized_workspace(a)), trim(&normalized_workspace(b)));
    if cfg!(windows) { a.eq_ignore_ascii_case(&b) } else { a == b }
}

/// The Codex project with `cwd` as one of its roots. New sessions start only in
/// these: Codex has no public way to add a folder as a project, and a session
/// started anywhere else shows in Codex without a workspace.
pub fn project_for_workspace<'a>(projects: &'a [Project], cwd: &str) -> Option<&'a Project> {
    projects
        .iter()
        .find(|p| p.roots.iter().any(|r| same_workspace(&r.path, cwd)))
}

/// Scheduling-time check: `cwd` must be a Codex project's folder.
pub fn require_project(cwd: &str) -> Result<Project> {
    let projects = list_projects().context("Could not read Codex's projects.")?;
    project_for_workspace(&projects, cwd)
        .cloned()
        .ok_or_else(|| anyhow!(NOT_A_PROJECT))
}

/// The names Codex itself reports, used to recognise what its New Session screen
/// shows. Labels on the screen are compared only with these, never with wording
/// written into this program, so a reworded or translated button simply stops
/// matching instead of being misread.
#[derive(Debug, Clone, Default)]
pub struct Vocabulary {
    /// `project/list`.
    pub projects: Vec<Project>,
    /// `collaborationMode/list`: the names of the Plan preset (e.g. "Plan").
    pub plan_names: Vec<String>,
    /// `experimentalFeature/list`: the goals feature's name and display name, when enabled.
    pub goal_names: Vec<String>,
}

const VOCABULARY_TTL: Duration = Duration::from_secs(60);

/// A failed lookup is remembered this long, so a failing Codex isn't asked again
/// (with a new app-server each time) on every panel detection.
const VOCABULARY_ERROR_TTL: Duration = Duration::from_secs(15);

pub fn new_session_vocabulary() -> Result<Vocabulary> {
    use std::sync::{Mutex, OnceLock};
    type Cached = Option<(Instant, std::result::Result<Vocabulary, String>)>;
    static CACHE: OnceLock<Mutex<Cached>> = OnceLock::new();
    // Held across the fetch: overlapping detections wait for one lookup instead of
    // each starting an app-server of their own.
    let mut guard = CACHE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some((at, cached)) = guard.as_ref() {
        let ttl = if cached.is_ok() { VOCABULARY_TTL } else { VOCABULARY_ERROR_TTL };
        if at.elapsed() < ttl {
            return cached.clone().map_err(|e| anyhow!(e));
        }
    }
    let fetched = fetch_vocabulary();
    *guard = Some((Instant::now(), fetched.as_ref().map(Clone::clone).map_err(|e| format!("{e:#}"))));
    fetched
}

fn fetch_vocabulary() -> Result<Vocabulary> {
    let mut app = AppServer::start_with(true)?;
    let projects = app.list_pages("project/list", json!({}))?;
    let plan_names = app
        .request("collaborationMode/list", json!({}), Duration::from_secs(10))
        .ok()
        .and_then(|r| r["data"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter(|entry| entry["mode"] == "plan")
        .filter_map(|entry| entry["name"].as_str().map(str::to_owned))
        .collect();
    let goal_names = app
        .list_pages::<Value>("experimentalFeature/list", json!({}))
        .unwrap_or_default()
        .iter()
        .filter(|f| f["name"] == "goals" && f["enabled"] == true)
        .flat_map(|f| [f["name"].as_str(), f["displayName"].as_str()])
        .flatten()
        .map(str::to_owned)
        .collect();
    Ok(Vocabulary { projects, plan_names, goal_names })
}

pub fn check_new_session_directives(target: &crate::model::NewSession) -> Result<()> {
    if target.mode == crate::model::SessionMode::Default {
        return Ok(());
    }
    new_session_connection(&target.cwd, |app| checked_mode(app, target.mode)).map(|_| ())
}

fn checked_mode(app: &mut AppServer, mode: crate::model::SessionMode) -> Result<Option<Value>> {
    use crate::model::SessionMode;
    match mode {
        SessionMode::Default => Ok(None),
        SessionMode::Plan => app.plan_preset().map(Some),
        SessionMode::Goal => app.require_goals().map(|()| None),
    }
}

/// Ordinary Windows paths preserve the spelling from project/list. Translate
/// only verbatim drive/UNC prefixes that would break project association.
pub fn normalized_workspace(cwd: &str) -> Cow<'_, str> {
    #[cfg(windows)]
    {
        if let Some(path) = cwd.strip_prefix(r"\\?\") {
            if path
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("UNC\\"))
            {
                return Cow::Owned(format!(r"\\{}", &path[4..]));
            }
            if path.as_bytes().get(1) == Some(&b':') {
                return Cow::Borrowed(path);
            }
        }
    }
    Cow::Borrowed(cwd)
}

pub fn validate_workspace(cwd: &str) -> Result<()> {
    let path = Path::new(cwd);
    if (cfg!(windows) && cwd.starts_with(r"\\?\")) || !path.is_absolute() || !path.is_dir() {
        bail!("Choose an existing absolute working directory.");
    }
    Ok(())
}

/// How long auto-resume's app-server may run the first turn (see `run_new_session`).
const STANDALONE_TURN_TIMEOUT: Duration = Duration::from_secs(12 * 60 * 60);
const GOAL_MAX_CHARS: usize = 4000;

fn plan_collaboration_mode(
    target: &crate::model::NewSession,
    preset: &Value,
    thread: &Value,
) -> Option<Value> {
    let explicit_model = target.model.as_deref().filter(|s| !s.is_empty());
    let explicit_effort = target.reasoning_effort.as_deref().filter(|s| !s.is_empty());
    let model = explicit_model
        .or_else(|| preset["model"].as_str())
        .or_else(|| thread["model"].as_str())?;
    let effort = explicit_effort
        .map(|e| json!(e))
        .or_else(|| preset.get("reasoning_effort").filter(|v| !v.is_null()).cloned())
        .unwrap_or_else(|| thread["reasoningEffort"].clone());
    Some(json!({
        "mode": "plan",
        "settings": {
            "model": model,
            "reasoning_effort": effort,
            "developer_instructions": null
        }
    }))
}

fn goal_objective(prompt: &str) -> String {
    prompt.trim().chars().take(GOAL_MAX_CHARS).collect()
}

/// Recorded per run (`runs.session_transport`): new sessions run on auto-resume's own
/// app-server. Older rows may say "proxy" (Codex Desktop's, no longer used) or
/// "standalone-timeout".
pub const TRANSPORT_STANDALONE: &str = "standalone";

/// Whether a recorded transport ran on auto-resume's own app-server.
pub fn is_standalone_transport(transport: &str) -> bool {
    transport.starts_with(TRANSPORT_STANDALONE)
}

/// auto-resume's own `codex app-server` in `cwd`, after a read-only `preflight`.
fn new_session_connection<T>(
    cwd: &str,
    preflight: impl FnOnce(&mut AppServer) -> Result<T>,
) -> Result<(AppServer, T)> {
    let mut app = AppServer::start_in(true, Some(cwd))?;
    let checked = preflight(&mut app)?;
    Ok((app, checked))
}

/// New sessions running on auto-resume's own `codex app-server` child in this process.
/// Codex Desktop doesn't show those while they run, and quitting this process ends them.
static STANDALONE_RUNNING: AtomicUsize = AtomicUsize::new(0);

/// How many new sessions are starting or running in this process right now (the
/// desktop app shows it on the pill and asks before quitting or updating).
pub fn standalone_sessions_running() -> usize {
    STANDALONE_RUNNING.load(Ordering::SeqCst)
}

/// Counts one standalone session while it lives, including through a panic.
struct StandaloneRun;

impl StandaloneRun {
    fn start() -> Self {
        STANDALONE_RUNNING.fetch_add(1, Ordering::SeqCst);
        StandaloneRun
    }
}

impl Drop for StandaloneRun {
    fn drop(&mut self) {
        STANDALONE_RUNNING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Run a single scheduled turn in a new, durable session owned by this connection.
pub fn run_new_session(
    target: &crate::model::NewSession,
    prompt: &str,
    attachments: &[Attachment],
    title: Option<&str>,
    check_ownership: impl Fn() -> Result<()>,
    record_thread: impl FnOnce(&str, &str) -> Result<()>,
) -> (crate::model::ScheduleState, Option<&'static str>) {
    use crate::model::ScheduleState as State;
    let fail = |detail| (State::Failed, Some(detail));
    let unknown = |detail| (State::Unknown, Some(detail));
    let cwd = normalized_workspace(&target.cwd);
    if validate_workspace(&cwd).is_err() {
        return fail("The selected workspace no longer exists.");
    }
    // Counted until this function returns (the child is stopped right after).
    let _running = StandaloneRun::start();
    let connection = new_session_connection(&cwd, |app| {
        let account_ok = app.account_type()? == "chatgpt";
        let plan = if account_ok { checked_mode(app, target.mode)? } else { None };
        let projects: Vec<Project> = app.list_pages("project/list", json!({}))?;
        let project = project_for_workspace(&projects, &cwd).map(|p| p.id.clone());
        Ok((account_ok, plan, project))
    });
    let Ok((mut app, (account_ok, plan, project))) = connection else {
        return fail("Could not confirm the Codex login, projects or selected session mode.");
    };
    if !account_ok {
        return (State::Refused, Some("A Codex subscription login is required."));
    }
    // Checked again here: the folder may have been removed from Codex's projects since.
    let Some(project) = project else {
        return (State::Refused, Some(NOT_A_PROJECT));
    };
    let mut params = json!({
        "cwd": cwd,
        "ephemeral": false,
        "approvalPolicy": "never",
        "sandbox": target.sandbox.as_str(),
        "modelProvider": "openai",
    });
    params["projectId"] = json!(project);
    if let Some(model) = target.model.as_deref().filter(|s| !s.is_empty()) {
        params["model"] = json!(model);
    }
    if check_ownership().is_err() {
        return unknown(
            "The scheduled run could no longer be confirmed before starting a session.",
        );
    }
    let thread = match app.request_outcome("thread/start", params, QUEUE_TIMEOUT) {
        Ok(thread) => thread,
        Err(QueueError::TimedOut(_)) => {
            return unknown("Could not confirm new session creation. Check Codex.")
        }
        Err(_) => return fail("Codex rejected new session creation."),
    };
    let Some(thread_id) = thread.pointer("/thread/id").and_then(Value::as_str) else {
        return unknown("Codex did not return the new session identifier.");
    };
    if record_thread(thread_id, TRANSPORT_STANDALONE).is_err() {
        return unknown("Could not record the new session locally.");
    }
    if thread["modelProvider"] != "openai" {
        return (
            State::Refused,
            Some("Codex did not confirm the first-party model provider."),
        );
    }

    // Best-effort persist explicit model / reasoning effort onto the thread settings
    // so the chosen model and effort stick when reopened in Codex Desktop.
    let explicit_model = target.model.as_deref().filter(|s| !s.is_empty());
    let explicit_effort = target.reasoning_effort.as_deref().filter(|s| !s.is_empty());
    if explicit_model.is_some() || explicit_effort.is_some() {
        let mut settings = json!({ "threadId": thread_id });
        if let Some(m) = explicit_model {
            settings["model"] = json!(m);
        }
        if let Some(e) = explicit_effort {
            settings["effort"] = json!(e);
        }
        let _ = app.request("thread/settings/update", settings, Duration::from_secs(10));
    }

    let mut title_to_retry = None;
    if let Some(name) = title {
        if app
            .request(
                "thread/name/set",
                json!({"threadId": thread_id, "name": name}),
                Duration::from_secs(10),
            )
            .is_err()
        {
            title_to_retry = Some(name);
        }
    }

    let text = crate::attach::compose(prompt, attachments);
    let images: Vec<(&str, &[u8])> = attachments
        .iter()
        .filter_map(Attachment::as_image)
        .collect();
    let mut turn_params = json!({
        "threadId": thread_id,
        "input": queue_input(&text, &images),
        "clientUserMessageId": uuid::Uuid::new_v4().to_string(),
    });
    if let Some(preset) = plan {
        let Some(mode) = plan_collaboration_mode(target, &preset, &thread) else {
            return fail("Codex did not return a model for Plan mode.");
        };
        turn_params["collaborationMode"] = mode;
    } else {
        if let Some(m) = explicit_model {
            turn_params["model"] = json!(m);
        }
        if let Some(e) = explicit_effort {
            turn_params["effort"] = json!(e);
        }
    }

    if target.mode == crate::model::SessionMode::Goal {
        match app.request_outcome(
            "thread/goal/set",
            json!({
                "threadId": thread_id,
                "origin": "user",
                "objective": goal_objective(prompt),
                "tokenBudget": null,
            }),
            QUEUE_TIMEOUT,
        ) {
            Ok(_) => {}
            Err(QueueError::TimedOut(_)) => {
                return unknown("Could not confirm that Codex set the goal.")
            }
            Err(_) => return fail("Codex rejected the scheduled goal."),
        }
    }
    if check_ownership().is_err() {
        return unknown(
            "The scheduled run could no longer be confirmed before the first turn.",
        );
    }
    // auto-resume's app-server runs the turn itself and stops it when auto-resume lets
    // go of it, so it gets a long time.
    let deadline = Instant::now() + STANDALONE_TURN_TIMEOUT;
    let turn = match app.request_outcome("turn/start", turn_params, QUEUE_TIMEOUT) {
        Ok(turn) => turn,
        Err(QueueError::TimedOut(_)) => {
            return unknown("Could not confirm that the first turn started. Check Codex.")
        }
        Err(_) => return fail("Codex rejected the scheduled first turn."),
    };
    let Some(turn_id) = turn.pointer("/turn/id").and_then(Value::as_str) else {
        return unknown("Codex did not return the first turn identifier.");
    };
    let Some(done) = app.wait_for_turn(thread_id, turn_id, deadline) else {
        if Instant::now() >= deadline {
            return unknown(
                "The first turn was still running after 12 hours and was stopped. Check Codex.",
            );
        }
        return unknown("First-turn completion could not be confirmed. Check Codex.");
    };
    if matches!(done.status.as_str(), "failed" | "interrupted") {
        return fail("The scheduled first turn failed or was interrupted.");
    }
    if done.status != "completed" {
        return unknown("Codex reported an unfamiliar first-turn status.");
    }
    if let Some(name) = title_to_retry {
        if app
            .request(
                "thread/name/set",
                json!({"threadId": thread_id, "name": name}),
                QUEUE_TIMEOUT,
            )
            .is_err()
        {
            return (
                State::Completed,
                Some("The first turn completed, but Codex did not confirm the custom title."),
            );
        }
    }
    (State::Completed, None)
}

/// Pick up a new session whose first turn was cut off because the process running
/// it on its own app-server stopped (quit, update or crash). Codex saves that turn as
/// `interrupted` and never resumes it by itself, so this resumes the thread on a
/// fresh app-server and sends one follow-up turn: no input (what Codex Desktop does
/// after it restarts) or "Continue where you left off.".
pub fn continue_new_session(
    target: &crate::model::NewSession,
    thread_id: &str,
    follow_up: crate::store::FollowUp,
    check_ownership: impl Fn() -> Result<()>,
) -> (crate::model::ScheduleState, Option<&'static str>) {
    use crate::model::ScheduleState as State;
    let cwd = normalized_workspace(&target.cwd);
    if validate_workspace(&cwd).is_err() {
        return (State::Failed, Some("The selected workspace no longer exists."));
    }
    let _running = StandaloneRun::start();
    let Ok(mut app) = AppServer::start_in(true, Some(&cwd)) else {
        return (
            State::Unknown,
            Some("auto-resume restarted during the first turn and could not reopen the session. Check Codex."),
        );
    };
    let resumed = app.request_outcome(
        "thread/resume",
        json!({
            "threadId": thread_id,
            "cwd": cwd,
            "approvalPolicy": "never",
            "sandbox": target.sandbox.as_str(),
            "modelProvider": "openai",
        }),
        QUEUE_TIMEOUT,
    );
    let Ok(thread) = resumed else {
        return (
            State::Unknown,
            Some("auto-resume restarted during the first turn and could not reopen the session. Check Codex."),
        );
    };
    // Only the scheduled first turn may be there: more turns mean the session was
    // already picked up in Codex, and auto-resume leaves it alone.
    let turns = thread.pointer("/thread/turns").and_then(Value::as_array).cloned().unwrap_or_default();
    let status = match turns.as_slice() {
        [] => {
            return (
                State::Failed,
                Some("auto-resume stopped before the first turn started; the scheduled prompt was not sent."),
            )
        }
        [first] => first["status"].as_str().unwrap_or_default().to_owned(),
        _ => {
            return (
                State::Completed,
                Some("auto-resume restarted during the first turn; the session was continued in Codex."),
            )
        }
    };
    match status.as_str() {
        // It finished before auto-resume stopped; only the result went unrecorded.
        "completed" => return (State::Completed, None),
        "failed" => return (State::Failed, Some("The scheduled first turn failed or was interrupted.")),
        "interrupted" => {}
        // Still running somewhere else (another auto-resume process or Codex): never
        // start a second turn alongside it.
        "inProgress" => {
            return (State::Unknown, Some("The first turn is still running elsewhere. Check Codex."))
        }
        _ => return (State::Unknown, Some("Codex reported an unfamiliar first-turn status.")),
    }
    match app.account_type() {
        Ok(account) if account == "chatgpt" => {}
        Ok(_) => return (State::Refused, Some("A Codex subscription login is required.")),
        Err(_) => {
            return (
                State::Unknown,
                Some("auto-resume restarted during the first turn and could not confirm the Codex login. Check Codex."),
            );
        }
    }
    if thread["modelProvider"] != "openai" {
        return (
            State::Refused,
            Some("Codex did not confirm the first-party model provider."),
        );
    }
    let input = match follow_up {
        crate::store::FollowUp::Empty => json!([]),
        crate::store::FollowUp::Continue => {
            json!([{"type": "text", "text": "Continue where you left off.", "text_elements": []}])
        }
    };
    if check_ownership().is_err() {
        return (
            State::Unknown,
            Some("The scheduled run could no longer be confirmed before continuing it."),
        );
    }
    let deadline = Instant::now() + STANDALONE_TURN_TIMEOUT;
    let mut turn_params = json!({"threadId": thread_id, "input": input});
    // Keep the session's collaboration mode (Plan) for the follow-up, as its first
    // turn had it; the thread's model and effort carry over on their own. Never
    // silently downgrade a Plan session to Default if `thread/resume` omits it.
    if let Some(mode) = thread.get("collaborationMode").filter(|m| m.is_object()) {
        turn_params["collaborationMode"] = mode.clone();
    } else if target.mode == crate::model::SessionMode::Plan {
        let plan = app
            .plan_preset()
            .ok()
            .and_then(|preset| plan_collaboration_mode(target, &preset, &thread));
        let Some(mode) = plan else {
            return (
                State::Unknown,
                Some("Could not confirm Plan mode before continuing the session. Check Codex."),
            );
        };
        turn_params["collaborationMode"] = mode;
    }
    let turn = match app.request_outcome("turn/start", turn_params, QUEUE_TIMEOUT) {
        Ok(turn) => turn,
        Err(QueueError::TimedOut(_)) => {
            return (State::Unknown, Some("Could not confirm that the follow-up turn started. Check Codex."))
        }
        Err(_) => return (State::Failed, Some("Codex rejected the follow-up turn after auto-resume restarted.")),
    };
    let Some(turn_id) = turn.pointer("/turn/id").and_then(Value::as_str) else {
        return (State::Unknown, Some("Codex did not return the follow-up turn identifier."));
    };
    match app.wait_for_turn(thread_id, turn_id, deadline) {
        Some(done) if done.status == "completed" => (
            State::Completed,
            Some(match follow_up {
                crate::store::FollowUp::Empty => {
                    "auto-resume restarted during the first turn; Codex followed up where it stopped."
                }
                crate::store::FollowUp::Continue => {
                    "auto-resume restarted during the first turn; it continued where it left off."
                }
            }),
        ),
        Some(done) if matches!(done.status.as_str(), "failed" | "interrupted") => {
            (State::Failed, Some("The follow-up turn after auto-resume restarted failed or was interrupted."))
        }
        Some(_) => (State::Unknown, Some("Codex reported an unfamiliar follow-up turn status.")),
        None => (State::Unknown, Some("Follow-up turn completion could not be confirmed. Check Codex.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_list_title_falls_back_to_preview() {
        for (row, expected) in [
            (json!({"name": "Chosen", "preview": "First message"}), Some("Chosen")),
            (json!({"name": null, "preview": "First message"}), Some("First message")),
            (json!({"name": " \t", "preview": " one\r\n  two\tthree "}), Some("one two three")),
            (json!({"preview": "  First message  "}), Some("First message")),
            (json!({"name": " ", "preview": "\n "}), None),
            (json!({}), None),
        ] {
            let mut row = row;
            row["id"] = json!("chat");
            let thread = ThreadSummary::from_list_entry(&row).unwrap();
            assert_eq!(thread.display_title(), expected);
        }
    }

    #[test]
    fn parses_queue_item_id_when_present() {
        assert_eq!(
            parse_item_id("Queued message 00000000-0000-4000-8000-000000000001 for thread x").as_deref(),
            Some("00000000-0000-4000-8000-000000000001")
        );
        assert_eq!(parse_item_id("ok"), None);
    }

    #[test]
    fn reads_the_goal_status_or_none() {
        let with = json!({ "goal": { "threadId": "t", "objective": "o", "status": "usageLimited" } });
        assert_eq!(goal_status(&with).as_deref(), Some(GOAL_USAGE_LIMITED));
        assert_eq!(goal_status(&json!({ "goal": null })), None);
        assert_eq!(goal_status(&json!({})), None);
    }

    #[test]
    fn detects_queue_help_vs_root_help() {
        assert!(is_queue_help(
            "Queue a message for an existing session\n\nUsage: codex queue [OPTIONS] --thread <THREAD> --message <TEXT>"
        ));
        assert!(!is_queue_help(
            "Codex CLI\n\nUsage: codex [OPTIONS] [PROMPT]\n       codex [OPTIONS] <COMMAND> [ARGS]"
        ));
    }

    #[cfg(windows)]
    #[test]
    fn timeout_kills_a_hung_command_windows() {
        let mut cmd = Command::new("ping");
        cmd.args(["-n", "6", "127.0.0.1"]);
        let started = Instant::now();
        assert!(run_with_timeout(cmd, Duration::from_millis(250)).unwrap().is_none());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[cfg(windows)]
    #[test]
    fn completed_command_returns_output_windows() {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "echo hi"]);
        let out = run_with_timeout(cmd, Duration::from_secs(5)).unwrap().unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hi");
    }

    #[test]
    fn new_sessions_only_match_codex_project_folders() {
        let project = |id: &str, roots: &[&str]| Project {
            id: id.into(),
            name: id.into(),
            roots: roots.iter().map(|r| ProjectRoot { path: (*r).into() }).collect(),
        };
        let projects = [project("a", &["/work/app"]), project("b", &["/work/lib", "/work/docs/"])];
        let id = |cwd| project_for_workspace(&projects, cwd).map(|p| p.id.as_str());
        assert_eq!(id("/work/app"), Some("a"));
        assert_eq!(id("/work/app/"), Some("a"));
        assert_eq!(id("/work/docs"), Some("b"));
        assert_eq!(id("/work/app/src"), None, "a subfolder is not the project");
        assert_eq!(id("/work/other"), None);
        assert_eq!(id("/work/App"), if cfg!(windows) { Some("a") } else { None });
    }

    #[test]
    fn plan_collaboration_mode_prefers_explicit_then_preset_then_thread() {
        use crate::model::{NewSession, SessionMode, SessionSandbox};
        let mut target = NewSession {
            cwd: "/w".into(),
            project_id: None,
            project_name: None,
            title: None,
            sandbox: SessionSandbox::WorkspaceWrite,
            mode: SessionMode::Plan,
            model: Some("gpt-5.6-luna".into()),
            reasoning_effort: Some("high".into()),
        };
        let preset = json!({"model": "gpt-preset", "reasoning_effort": "medium"});
        let thread = json!({"model": "gpt-thread", "reasoningEffort": "low"});
        let explicit = plan_collaboration_mode(&target, &preset, &thread).unwrap();
        assert_eq!(explicit["mode"], "plan");
        assert_eq!(explicit["settings"]["model"], "gpt-5.6-luna");
        assert_eq!(explicit["settings"]["reasoning_effort"], "high");

        target.model = None;
        target.reasoning_effort = None;
        let from_preset = plan_collaboration_mode(&target, &preset, &thread).unwrap();
        assert_eq!(from_preset["settings"]["model"], "gpt-preset");
        assert_eq!(from_preset["settings"]["reasoning_effort"], "medium");

        let from_thread = plan_collaboration_mode(&target, &json!({}), &thread).unwrap();
        assert_eq!(from_thread["settings"]["model"], "gpt-thread");
        assert_eq!(from_thread["settings"]["reasoning_effort"], "low");

        assert!(plan_collaboration_mode(&target, &json!({}), &json!({})).is_none());
    }

    #[test]
    fn standalone_count_falls_back_even_after_a_panic() {
        let before = standalone_sessions_running();
        {
            let _a = StandaloneRun::start();
            assert_eq!(standalone_sessions_running(), before + 1);
        }
        let r = std::panic::catch_unwind(|| {
            let _b = StandaloneRun::start();
            panic!("worker failed");
        });
        assert!(r.is_err());
        assert_eq!(standalone_sessions_running(), before);
    }

    #[test]
    fn buffered_turn_completions_preserve_target_across_other_threads() {
        let mut buf = Vec::new();
        record_turn_completed(
            &mut buf,
            &json!({"method": "turn/completed", "params": {"threadId": "t-ours", "turn": {"id": "turn-1", "status": "completed"}}}),
        );
        record_turn_completed(
            &mut buf,
            &json!({"method": "turn/completed", "params": {"threadId": "t-other", "turn": {"id": "turn-9", "status": "interrupted"}}}),
        );
        let ours = take_finished_turn(&mut buf, "t-ours", "turn-1").expect("our turn must not be overwritten");
        assert_eq!(ours.status, "completed");
        assert!(take_finished_turn(&mut buf, "t-ours", "turn-1").is_none());
        let other = take_finished_turn(&mut buf, "t-other", "turn-9").expect("other turn stays buffered");
        assert_eq!(other.status, "interrupted");
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_a_hung_command() {
        let mut cmd = Command::new("sleep");
        cmd.arg("5");
        let started = Instant::now();
        assert!(run_with_timeout(cmd, Duration::from_millis(200)).unwrap().is_none());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[cfg(unix)]
    #[test]
    fn completed_command_returns_output() {
        let mut cmd = Command::new("echo");
        cmd.arg("hi");
        let out = run_with_timeout(cmd, Duration::from_secs(5)).unwrap().unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hi");
    }
}


#[cfg(test)]
mod attachment_payload_tests {
    use super::queue_input;

    #[test]
    fn image_payload_is_a_data_url_beside_the_text() {
        let v = queue_input("Review.", &[("image/png", b"f")]);
        assert_eq!(v[0]["type"], "text");
        assert_eq!(v[0]["text"], "Review.");
        assert_eq!(v[1]["type"], "image");
        assert_eq!(v[1]["url"], "data:image/png;base64,Zg==");
    }
}

#[cfg(test)]
mod skills_tests {

    #[test]
    fn skills_list_keeps_enabled_skills_once_and_drops_repo_skills_without_a_folder() {
        let v = serde_json::json!({ "data": [
            { "cwd": "/w", "errors": [], "skills": [
                { "name": "wait-what", "description": "Long.", "shortDescription": "Short.",
                  "path": "/h/.agents/skills/wait-what/SKILL.md", "scope": "user", "enabled": true },
                { "name": "inspire", "description": "D", "path": "/h/.agents/skills/inspire/SKILL.md",
                  "scope": "user", "enabled": true, "interface": { "displayName": "INSPIRE", "shortDescription": "HEP" } },
                { "name": "off", "description": "D", "path": "/h/off/SKILL.md", "scope": "user", "enabled": false },
                { "name": "local", "description": "D", "path": "/w/.agents/skills/local/SKILL.md", "scope": "repo", "enabled": true }
            ]},
            { "cwd": "/v", "errors": [], "skills": [
                { "name": "wait-what", "description": "Long.", "path": "/h/.agents/skills/wait-what/SKILL.md",
                  "scope": "user", "enabled": true }
            ]}
        ]});
        let with_cwd = super::parse_skills(&v, false).unwrap();
        let names: Vec<_> = with_cwd.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["wait-what", "inspire", "local"]);
        assert_eq!(with_cwd[0].description, "Short.");
        assert_eq!(with_cwd[1].display_name.as_deref(), Some("INSPIRE"));
        assert_eq!(with_cwd[1].description, "HEP");
        let without = super::parse_skills(&v, true).unwrap();
        assert!(without.iter().all(|s| s.scope != "repo"));
        assert!(super::parse_skills(&serde_json::json!({}), false).is_err());
    }

    #[test]
    fn mcp_servers_filters_internal_plumbing_and_sorts_user_servers_first() {
        let page1 = serde_json::json!({
            "data": [
                { "name": "codex_app", "pluginId": "codex-app-tools@openai-bundled", "authStatus": "unsupported", "runtimeStatus": null, "tools": {}, "resources": [] },
                { "name": "cua_repl", "pluginId": "unified-computer-use@openai-bundled", "authStatus": "unsupported", "runtimeStatus": null, "tools": { "js": {} }, "resources": [] },
                { "name": "node_repl", "pluginId": null, "authStatus": "unsupported", "runtimeStatus": null, "tools": { "js": {} }, "resources": [] },
                {
                    "name": "codex_apps",
                    "pluginId": null,
                    "authStatus": "bearerToken",
                    "runtimeStatus": null,
                    "tools": { "zeta": {}, "alpha": {} },
                    "resources": [
                        { "name": "plugin_connector_1p_abc", "uri": "plugin://plugin_connector_1p_abc" },
                        { "name": "Workspace Docs", "uri": "docs://workspace" }
                    ]
                }
            ]
        });
        let page2 = serde_json::json!({
            "data": [
                {
                    "name": "llm_for_zotero",
                    "pluginId": null,
                    "authStatus": "bearerToken",
                    "runtimeStatus": null,
                    "tools": { "paper_read": {}, "library_search": {} },
                    "resources": []
                },
                {
                    "name": "llm_for_zotero",
                    "pluginId": null,
                    "authStatus": "bearerToken",
                    "runtimeStatus": null,
                    "tools": { "paper_read": {} },
                    "resources": []
                }
            ]
        });
        let parsed = super::parse_mcp_servers(&[page1, page2]).unwrap();
        let names: Vec<_> = parsed.iter().map(|s| (s.name.as_str(), s.builtin)).collect();
        assert_eq!(names, [("llm_for_zotero", false), ("codex_apps", true)]);
        assert_eq!(parsed[0].tools, ["library_search", "paper_read"]);
        assert_eq!(parsed[1].tools, ["alpha", "zeta"]);
        assert_eq!(parsed[1].resources.len(), 1);
        assert_eq!(parsed[1].resources[0].name, "Workspace Docs");
        assert!(super::parse_mcp_servers(&[serde_json::json!({})]).is_err());
    }

    #[test]
    fn model_list_parses_visible_models_and_efforts() {
        let page = serde_json::json!({
            "data": [
                {
                    "id": "gpt-5.6-luna",
                    "model": "gpt-5.6-luna",
                    "displayName": "GPT-5.6 Luna",
                    "description": "Flagship",
                    "hidden": false,
                    "isDefault": true,
                    "defaultReasoningEffort": "medium",
                    "supportedReasoningEfforts": [
                        { "reasoningEffort": "low", "description": "Fast" },
                        { "reasoningEffort": "medium", "description": "Balanced" },
                        { "reasoningEffort": "high", "description": "Thorough" }
                    ]
                },
                {
                    "id": "secret-hidden",
                    "model": "secret-hidden",
                    "displayName": "Hidden",
                    "description": "",
                    "hidden": true,
                    "isDefault": false,
                    "defaultReasoningEffort": "low",
                    "supportedReasoningEfforts": []
                }
            ]
        });
        let models = super::parse_models(&[page]).unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].model, "gpt-5.6-luna");
        assert_eq!(models[0].display_name, "GPT-5.6 Luna");
        assert!(models[0].is_default);
        assert_eq!(models[0].default_reasoning_effort, "medium");
        let efforts: Vec<_> = models[0]
            .supported_reasoning_efforts
            .iter()
            .map(|e| e.value.as_str())
            .collect();
        assert_eq!(efforts, ["low", "medium", "high"]);
        assert!(super::parse_models(&[serde_json::json!({})]).is_err());

        let cfg = serde_json::json!({
            "config": { "model": "gpt-5.6-luna", "model_reasoning_effort": "high" }
        });
        let (cm, ce) = super::parse_config_model_defaults(&cfg);
        assert_eq!(cm.as_deref(), Some("gpt-5.6-luna"));
        assert_eq!(ce.as_deref(), Some("high"));
        assert_eq!(
            super::merge_model_defaults(cm, ce, &models),
            (Some("gpt-5.6-luna".into()), Some("high".into()))
        );
        // When config omits effort, fall back to the matched model's catalog default.
        assert_eq!(
            super::merge_model_defaults(Some("gpt-5.6-luna".into()), None, &models),
            (Some("gpt-5.6-luna".into()), Some("medium".into()))
        );
        // When config omits both, fall back to the catalog's default model and effort.
        assert_eq!(
            super::merge_model_defaults(None, None, &models),
            (Some("gpt-5.6-luna".into()), Some("medium".into()))
        );
    }
}
