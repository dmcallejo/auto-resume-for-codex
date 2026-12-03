use crate::gate::RateLimits;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Output, Stdio};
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
    pub source: Option<String>,
    pub thread_source: Option<String>,
    pub updated_at: Option<i64>,
    pub recency_at: Option<i64>,
    pub cwd: Option<String>,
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

/// Read-only app-server client. Used only for `account/read` and
/// `account/rateLimits/read`; it never resumes or starts a turn.
pub struct AppServer {
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<Value>,
    next_id: u64,
}

impl AppServer {
    pub fn start() -> Result<Self> {
        Self::start_with(false)
    }

    /// `experimental`: opt in to Codex's experimental app-server methods
    /// (`capabilities.experimentalApi`), needed only for `thread/queue/add`.
    fn start_with(experimental: bool) -> Result<Self> {
        let mut child = codex_command()?
            .arg("app-server")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("spawn `codex app-server`")?;
        let stdin = child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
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
        });
        let mut s = Self {
            child,
            stdin,
            rx,
            next_id: 1,
        };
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
        s.request("initialize", init, Duration::from_secs(30))
            .context("initialize app-server")?;
        s.send(json!({"jsonrpc":"2.0","method":"initialized","params":{}}))?;
        Ok(s)
    }

    fn send(&mut self, v: Value) -> Result<()> {
        let line = serde_json::to_string(&v)?;
        self.stdin.write_all(line.as_bytes())?;
        self.stdin.write_all(b"\n")?;
        self.stdin.flush()?;
        Ok(())
    }

    fn request(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        self.request_outcome(method, params, timeout).map_err(|e| match e {
            QueueError::Failed(m) | QueueError::TimedOut(m) => anyhow!(m),
        })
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
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .map_err(|e| QueueError::Failed(format!("app-server write failed: {e:#}")))?;
        let deadline = Instant::now() + timeout;
        loop {
            let remain = deadline.saturating_duration_since(Instant::now());
            if remain.is_zero() {
                return Err(QueueError::TimedOut(format!("app-server request timed out ({method})")));
            }
            let v = match self.rx.recv_timeout(remain) {
                Ok(v) => v,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(QueueError::TimedOut(format!("app-server request timed out ({method})")))
                }
                Err(e) => return Err(QueueError::Failed(format!("app-server read failed: {e}"))),
            };
            if v.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(err) = v.get("error") {
                    return Err(QueueError::Failed(format!(
                        "app-server error: {}",
                        err.get("message").and_then(Value::as_str).unwrap_or("unknown")
                    )));
                }
                return Ok(v.get("result").cloned().unwrap_or(Value::Null));
            }
            // No server requests are expected (no turn is started); ignore events.
        }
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

    /// Read-only `thread/list`. `source_kinds = None` uses the server default.
    ///
    /// Two reads, merged: the default listing (which scans and repairs the session
    /// files) and the state database's index (`useStateDbOnly`, a stable parameter).
    /// The default listing can leave out chats the app shows in its sidebar (seen with
    /// codex-cli 0.173: 16 of 24 chats, newer ones among the missing); the index has
    /// them. A CLI that rejects the index read still gets the default listing.
    pub fn thread_list(&mut self, source_kinds: Option<&[String]>) -> Result<Vec<ThreadSummary>> {
        let scanned = self.thread_list_page(source_kinds, false)?;
        match self.thread_list_page(source_kinds, true) {
            Ok(indexed) => Ok(merge_thread_lists(scanned, indexed, THREAD_LIST_LIMIT)),
            Err(_) => Ok(scanned),
        }
    }

    fn thread_list_page(&mut self, source_kinds: Option<&[String]>, state_db_only: bool) -> Result<Vec<ThreadSummary>> {
        let mut params = json!({
            "limit": THREAD_LIST_LIMIT,
            "sortKey": "updated_at",
            "sortDirection": "desc",
            "archived": false
        });
        if let Some(kinds) = source_kinds {
            params["sourceKinds"] = json!(kinds);
        }
        if state_db_only {
            params["useStateDbOnly"] = json!(true);
        }
        let v = self.request("thread/list", params, Duration::from_secs(30))?;
        parse_thread_list(&v)
    }
}

/// Page size of each `thread/list` read, and the most chats the picker shows.
const THREAD_LIST_LIMIT: usize = 100;

fn parse_thread_list(v: &Value) -> Result<Vec<ThreadSummary>> {
    let arr = v
        .get("data")
        .or_else(|| v.get("items"))
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("thread/list returned no data array"))?;
    let mut out = Vec::with_capacity(arr.len());
    for t in arr {
        let id = t
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if id.is_empty() {
            continue;
        }
        out.push(ThreadSummary {
            id,
            name: t.get("name").and_then(Value::as_str).map(str::to_owned),
            source: value_to_str(t.get("source")),
            thread_source: value_to_str(t.get("threadSource")),
            updated_at: t.get("updatedAt").and_then(Value::as_i64),
            recency_at: t.get("recencyAt").and_then(Value::as_i64),
            cwd: t.get("cwd").and_then(Value::as_str).map(str::to_owned),
        });
    }
    Ok(out)
}

/// Both listings in one, each chat once (the default listing's copy wins), newest
/// first by `updatedAt` as each read is sorted, cut to `limit`.
fn merge_thread_lists(scanned: Vec<ThreadSummary>, indexed: Vec<ThreadSummary>, limit: usize) -> Vec<ThreadSummary> {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<ThreadSummary> = scanned
        .into_iter()
        .chain(indexed)
        .filter(|t| seen.insert(t.id.clone()))
        .collect();
    // Stable: chats with equal (or no) times keep the order the server gave.
    out.sort_by(|a, b| b.updated_at.unwrap_or(i64::MIN).cmp(&a.updated_at.unwrap_or(i64::MIN)));
    out.truncate(limit);
    out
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

fn value_to_str(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Object(_)) => v.and_then(|x| serde_json::to_string(x).ok()),
        _ => None,
    }
}

impl Drop for AppServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_queue_item_id_when_present() {
        assert_eq!(
            parse_item_id("Queued message 00000000-0000-4000-8000-000000000001 for thread x").as_deref(),
            Some("00000000-0000-4000-8000-000000000001")
        );
        assert_eq!(parse_item_id("ok"), None);
    }

    fn thread(id: &str, updated_at: Option<i64>) -> ThreadSummary {
        ThreadSummary {
            id: id.into(),
            name: Some(format!("chat {id}")),
            source: Some("vscode".into()),
            thread_source: None,
            updated_at,
            recency_at: None,
            cwd: None,
        }
    }

    fn ids(list: &[ThreadSummary]) -> Vec<&str> {
        list.iter().map(|t| t.id.as_str()).collect()
    }

    #[test]
    fn merged_list_adds_indexed_chats_once_newest_first() {
        let scanned = vec![thread("a", Some(30)), thread("c", Some(10))];
        let indexed = vec![thread("b", Some(20)), thread("a", Some(30)), thread("d", None)];
        let merged = merge_thread_lists(scanned, indexed, 100);
        assert_eq!(ids(&merged), ["a", "b", "c", "d"]);
    }

    #[test]
    fn merged_list_keeps_the_scanned_copy_and_the_limit() {
        let mut renamed = thread("a", Some(30));
        renamed.name = Some("from the index".into());
        let merged = merge_thread_lists(vec![thread("a", Some(30))], vec![renamed, thread("b", Some(20))], 1);
        assert_eq!(ids(&merged), ["a"]);
        assert_eq!(merged[0].name.as_deref(), Some("chat a"));
    }

    #[test]
    fn parses_thread_list_rows_and_skips_rows_without_an_id() {
        let v = json!({ "data": [
            { "id": "t1", "name": "One", "source": "vscode", "updatedAt": 5, "cwd": "/w" },
            { "id": "", "name": "No id" },
            { "id": "t2", "source": { "subAgent": "other" } }
        ]});
        let rows = parse_thread_list(&v).unwrap();
        assert_eq!(ids(&rows), ["t1", "t2"]);
        assert_eq!(rows[0].updated_at, Some(5));
        assert_eq!(rows[1].source.as_deref(), Some(r#"{"subAgent":"other"}"#));
        assert!(parse_thread_list(&json!({})).is_err());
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
}
