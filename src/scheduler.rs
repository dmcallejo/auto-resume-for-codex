use crate::codex::{self, AppServer, QueueError};
use crate::model::{Run, Schedule, ScheduleState};
use crate::platform::{self, KeepAwake};
use crate::store::Store;
use anyhow::Result;
use chrono::Utc;

/// Minutes after a usage reset before an after-reset schedule fires.
pub const RESET_MARGIN_MIN: i64 = 2;
use uuid::Uuid;

/// A row still `queueing` after this long belongs to a stopped process: well past
/// the `codex queue` timeout, so a live insertion in another process is never touched.
const STALE_QUEUEING_SECS: i64 = 300;
/// Allow for app-server startup, discovery, turn acknowledgement and the 30-minute turn.
pub const STALE_NEW_RUN_SECS: i64 = 45 * 60;
/// How often a running new session marks itself alive (well under the stale age).
const HEARTBEAT_SECS: i64 = 60;
/// A new session on its own app-server whose heartbeat is older than this lost its
/// process (a live one beats every `HEARTBEAT_SECS`), so its turn was cut off.
const CONTINUE_AFTER_SECS: i64 = 3 * HEARTBEAT_SECS;
/// A gap between ticks longer than this means the machine slept (or the tick loop
/// just started).
const WAKE_GAP_SECS: i64 = 60;
/// How long to let other processes' heartbeats catch up before recovering stale runs.
const RECOVERY_GRACE_SECS: i64 = 2 * HEARTBEAT_SECS;

/// Keep-awake grace past a waiting schedule's fire time (covers a late tick).
const KEEP_AWAKE_WAIT_GRACE_SECS: i64 = 600;
/// Keep-awake grace after queueing, until Codex has picked the item up.
const KEEP_AWAKE_QUEUED_GRACE_SECS: i64 = 300;

pub struct Scheduler {
    store: Store,
    dry_run: bool,
    keep_awake: Box<dyn KeepAwake>,
    /// New-session runs this process is working on: (run id, worker).
    jobs: Vec<(String, std::thread::JoinHandle<()>)>,
    /// Wall-clock time of the previous tick, to notice a wake from sleep.
    last_tick: Option<i64>,
    /// Stale new-session runs are not recovered before this wall-clock time.
    recover_after: i64,
    /// Whether due new sessions are started here. `run --once` leaves them to a
    /// running scheduler: it would have to stay open for the whole first turn.
    start_sessions: bool,
}

impl Scheduler {
    pub fn new(store: Store, dry_run: bool) -> Self {
        Self {
            store,
            dry_run,
            keep_awake: platform::current().keep_awake(),
            jobs: Vec::new(),
            last_tick: None,
            recover_after: 0,
            start_sessions: true,
        }
    }

    pub fn tick(&mut self) -> Result<usize> {
        let res = self.tick_inner();
        if !self.dry_run {
            // Re-evaluate after fire_at resolution and queue transitions so a
            // newly-gated --after-reset --keep-awake schedule engages on the
            // same tick.
            if let Err(e) = self.ensure_keep_awake() {
                eprintln!("[keep-awake] failed: {e:#}; continuing without it");
            }
        }
        res
    }

    fn tick_inner(&mut self) -> Result<usize> {
        if !self.dry_run {
            self.jobs.retain(|(_, job)| !job.is_finished());
            // Runs still owned by a live worker here are skipped: the age check uses the
            // wall clock, which keeps going while the Mac sleeps, but the turn may still
            // finish after waking. A heartbeat covers runs owned by another process.
            // After a wake (or when this process starts), another process's run may
            // look stale only because its heartbeat hasn't caught up yet: give it a
            // grace period to beat first.
            let wall = Utc::now().timestamp();
            if self.last_tick.map_or(true, |t| wall - t > WAKE_GAP_SECS) {
                self.recover_after = wall + RECOVERY_GRACE_SECS;
            }
            self.last_tick = Some(wall);
            if wall >= self.recover_after {
                // Before stale runs are marked unknown: a cut-off session gets its
                // follow-up turn instead.
                if self.start_sessions {
                    if let Err(e) = self.continue_interrupted_sessions() {
                        eprintln!("[error] continuing interrupted sessions: {e:#}");
                    }
                }
                let live: Vec<&str> = self.jobs.iter().map(|(id, _)| id.as_str()).collect();
                self.store.recover_new_runs(STALE_NEW_RUN_SECS, &live)?;
            }
            if let Err(e) = self.ensure_keep_awake() {
                eprintln!("[keep-awake] failed: {e:#}; continuing without it");
            }
            let n = self.store.recover_interrupted(STALE_QUEUEING_SECS)?;
            if n > 0 {
                eprintln!(
                    "[unknown] {n} schedule(s) were interrupted while queueing; marked unknown, not retried"
                );
            }
        }

        let now = Utc::now();
        // One limits reading per tick for gate times and the pre-filter. The
        // check right before each after-reset insertion still reads fresh.
        let mut snapshot: Option<crate::gate::RateLimits> = None;
        let mut due = Vec::new();
        for mut schedule in self.store.active()? {
            if schedule.fire_at.is_none() {
                match self.limits_snapshot(&mut snapshot) {
                    Ok(limits) => {
                        let Some(gate) = self.pin_gate(&mut schedule, &limits)? else {
                            continue;
                        };
                        println!(
                            "[{}] {}: next reset gate at {}",
                            if self.dry_run { "dry-run" } else { "gate" },
                            short(&schedule.id),
                            gate.with_timezone(&chrono::Local)
                        );
                    }
                    Err(e) => {
                        eprintln!("[error] {}: gate: {e:#}", short(&schedule.id));
                        continue;
                    }
                }
            }
            let eligible = match (schedule.fire_at, schedule.stagger_at) {
                (Some(f), Some(st)) => f.max(st),
                (Some(f), None) => f,
                _ => continue,
            };
            if eligible <= now {
                due.push(schedule);
            }
        }
        if due.is_empty() {
            return Ok(0);
        }

        let mut ready = Vec::new();
        for mut schedule in due {
            if schedule.fire_kind.requires_gate() {
                match self.limits_snapshot(&mut snapshot) {
                    Ok(limits) if !limits.can_fire() => {
                        let Some(gate) = self.pin_gate(&mut schedule, &limits)? else {
                            continue;
                        };
                        println!(
                            "[{}] {}: still limited; next gate {}",
                            if self.dry_run { "dry-run" } else { "gate" },
                            short(&schedule.id),
                            gate.with_timezone(&chrono::Local)
                        );
                        continue;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        eprintln!("[error] {}: limits: {e:#}", short(&schedule.id));
                        continue;
                    }
                }
            }
            ready.push(schedule);
        }
        if !self.start_sessions {
            ready.retain(|s| {
                if s.new_session.is_some() {
                    println!(
                        "[skip] {}: new sessions are started by `auto-resume run` or the desktop app, not --once",
                        short(&s.id)
                    );
                }
                s.new_session.is_none()
            });
        }
        if ready.is_empty() {
            return Ok(0);
        }

        let stagger = self.store.stagger_minutes()?;
        if stagger > 0 {
            let anchor = self.store.stagger_anchor(stagger * 60)?;
            let assignments = assign_stagger_slots(&mut ready, now, stagger, anchor);
            if !self.dry_run {
                for (id, slot) in assignments {
                    self.store.set_stagger_at(&id, Some(slot))?;
                }
            }
        } else {
            ready.sort_by_key(|s| s.created_at);
        }

        let mut handled = 0;
        for mut schedule in ready {
            if let Some(t) = schedule.stagger_at {
                if t > now {
                    println!(
                        "[stagger] {}: waits until {}",
                        short(&schedule.id),
                        t.with_timezone(&chrono::Local)
                    );
                    continue;
                }
            }
            if schedule.fire_kind.requires_gate() {
                match self.read_limits() {
                    Ok(limits) if !limits.can_fire() => {
                        let Some(gate) = self.pin_gate(&mut schedule, &limits)? else {
                            continue;
                        };
                        println!(
                            "[{}] {}: limits used up; back to waiting_reset until {}",
                            if self.dry_run { "dry-run" } else { "gate" },
                            short(&schedule.id),
                            gate.with_timezone(&chrono::Local)
                        );
                        continue;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        eprintln!("[error] {}: limits: {e:#}", short(&schedule.id));
                        continue;
                    }
                }
            }
            let id = short(&schedule.id);
            let result = if schedule.new_session.is_some() {
                self.start_new_run(&schedule)
            } else {
                self.deliver(&schedule)
            };
            match result {
                Ok(()) => handled += 1,
                Err(e) => eprintln!("[error] {id}: {e:#}; will retry on the next tick"),
            }
        }
        Ok(handled)
    }

    fn pin_gate(
        &self,
        schedule: &mut Schedule,
        limits: &crate::gate::RateLimits,
    ) -> Result<Option<chrono::DateTime<Utc>>> {
        let gate = limits.gate_at(RESET_MARGIN_MIN);
        if !self.dry_run && !self.store.set_fire_at(schedule, gate)? {
            return Ok(None);
        }
        schedule.stagger_at = None;
        schedule.fire_at = Some(gate);
        Ok(Some(gate))
    }

    fn start_new_run(&mut self, schedule: &Schedule) -> Result<()> {
        if self.dry_run {
            println!(
                "[dry-run] {} would start a new Codex session",
                short(&schedule.id)
            );
            return Ok(());
        }
        // Everything that can fail is opened before the claim, so a claimed run
        // always gets its worker (or is finished right away below).
        let worker_store = self.store.reopen()?;
        let heartbeat_store = self.store.reopen()?;
        let run_id = Uuid::new_v4().to_string();
        let Some(claim) = self.store.claim_new(schedule, &run_id)? else {
            return Ok(());
        };
        let job_schedule = schedule.clone();
        let job_id = run_id.clone();
        self.spawn_session_job(
            &schedule.id,
            run_id,
            worker_store,
            heartbeat_store,
            "auto-resume-new-session",
            move |store| {
                if claim.attachments.iter().any(|a| a.is_unknown()) {
                    return (ScheduleState::Failed, Some("Could not load the scheduled attachments."));
                }
                codex::run_new_session(
                    job_schedule.new_session.as_ref().expect("new session"),
                    &job_schedule.message,
                    &claim.attachments,
                    claim.title.as_deref(),
                    || store.check_run_ownership(&job_id),
                    |id, transport| store.record_new_thread(&job_id, id, transport),
                )
            },
        )
    }

    /// New sessions cut off while running on a stopped process's own app-server (a
    /// quit, an update or a crash): resume each and send one follow-up turn. Codex
    /// saves such a turn as interrupted and never continues it by itself.
    fn continue_interrupted_sessions(&mut self) -> Result<()> {
        let follow_up = self.store.follow_up();
        loop {
            // Opened before the claim, so a claimed session always gets its worker
            // (a claim is final: each session is continued once).
            let worker_store = self.store.reopen()?;
            let heartbeat_store = self.store.reopen()?;
            let live: Vec<&str> = self.jobs.iter().map(|(id, _)| id.as_str()).collect();
            let Some(session) = self
                .store
                .claim_interrupted_sessions(CONTINUE_AFTER_SECS, &live, 1)?
                .pop()
            else {
                return Ok(());
            };
            println!(
                "[continue] {}: first turn was cut off by a restart; sending a follow-up turn ({})",
                short(&session.schedule_id),
                follow_up.as_str()
            );
            let run_id = session.run_id.clone();
            let schedule_id = session.schedule_id.clone();
            self.spawn_session_job(
                &schedule_id,
                run_id.clone(),
                worker_store,
                heartbeat_store,
                "auto-resume-continue",
                move |store| {
                    codex::continue_new_session(&session.target, &session.thread_id, follow_up, || {
                        store.check_run_ownership(&run_id)
                    })
                },
            )?;
        }
    }

    /// Run a new-session job on its own thread: keeps the schedule's heartbeat going,
    /// survives a panic, and records the result.
    fn spawn_session_job(
        &mut self,
        schedule_id: &str,
        run_id: String,
        worker_store: Store,
        heartbeat_store: Store,
        name: &str,
        work: impl FnOnce(&Store) -> (ScheduleState, Option<&'static str>) + Send + 'static,
    ) -> Result<()> {
        let job_schedule = schedule_id.to_owned();
        let job_id = run_id.clone();
        let job = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let beat = {
                    let done = done.clone();
                    let id = job_schedule.clone();
                    std::thread::spawn(move || {
                        // Wall-clock spacing, so the first beat after the Mac wakes is
                        // immediate rather than a full interval later.
                        let mut last = Utc::now().timestamp();
                        while !done.load(std::sync::atomic::Ordering::Relaxed) {
                            std::thread::sleep(std::time::Duration::from_secs(1));
                            let now = Utc::now().timestamp();
                            // A failed beat (busy database) is retried next second, so
                            // a live run never looks abandoned to another process.
                            if now - last >= HEARTBEAT_SECS && heartbeat_store.touch_running(&id).is_ok() {
                                last = now;
                            }
                        }
                    })
                };
                // A panic here must still stop the heartbeat and record the run;
                // otherwise it would look "running" forever. Whether the prompt
                // reached Codex is then unknown.
                let (state, detail) =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&worker_store)))
                        .unwrap_or((
                            ScheduleState::Unknown,
                            Some("The new session's worker stopped unexpectedly."),
                        ));
                done.store(true, std::sync::atomic::Ordering::Relaxed);
                let _ = beat.join();
                // The session already happened: a busy database must not turn its
                // result into "unknown" later, so recording is retried a few times.
                for attempt in 1..=5 {
                    match worker_store.finish_new_run(&job_schedule, &job_id, state, detail) {
                        Ok(()) => break,
                        Err(error) if attempt == 5 => {
                            eprintln!("[error] Could not record new session result: {error:#}");
                        }
                        Err(_) => std::thread::sleep(std::time::Duration::from_secs(2)),
                    }
                }
            });
        match job {
            Ok(handle) => self.jobs.push((run_id, handle)),
            Err(_) => self.store.finish_new_run(
                schedule_id,
                &run_id,
                ScheduleState::Failed,
                Some("Could not start the scheduler worker."),
            )?,
        }
        Ok(())
    }

    /// Hold a platform keep-awake assertion while opted-in schedules wait (fire
    /// time + 10 min), and for 5 min after one is queued so Codex can pick it up.
    /// While the turn runs, Codex's own "keep awake while running" setting is
    /// expected to take over. Re-evaluated every tick.
    fn ensure_keep_awake(&mut self) -> Result<()> {
        let until = self
            .store
            .keep_awake_until(KEEP_AWAKE_WAIT_GRACE_SECS, KEEP_AWAKE_QUEUED_GRACE_SECS)?;
        let _ = self.keep_awake.ensure(until)?;
        Ok(())
    }

    /// Read the limits at most once per tick (cached in `snapshot`).
    fn limits_snapshot(
        &self,
        snapshot: &mut Option<crate::gate::RateLimits>,
    ) -> Result<crate::gate::RateLimits> {
        if let Some(l) = snapshot {
            return Ok(l.clone());
        }
        let l = self.read_limits()?;
        *snapshot = Some(l.clone());
        Ok(l)
    }

    fn read_limits(&self) -> Result<crate::gate::RateLimits> {
        let mut app = AppServer::start()?;
        app.limits()
    }

    fn deliver(&mut self, schedule: &Schedule) -> Result<()> {
        let app_running = codex::app_running();
        if self.dry_run {
            println!(
                "[dry-run] {} would queue via codex queue (app_running={app_running}){}",
                short(&schedule.id),
                if schedule.resume_goal { ", resuming a usage-limited goal first" } else { "" }
            );
            return Ok(());
        }

        // Auth guard: the queued turn runs under the app's login, but refuse an
        // API-key setup before inserting so the user is not surprised by billing.
        let mut app = AppServer::start()?;
        let account = app.account_type()?;
        drop(app);
        // Claim atomically: if another `run` process got here first (or the
        // schedule was canceled meanwhile), do nothing. This prevents a
        // duplicate insertion when two scheduler processes share the store.
        if !self.store.claim_due(schedule)? {
            println!(
                "[skip] {}: already claimed by another run or canceled",
                short(&schedule.id)
            );
            return Ok(());
        }
        if account != "chatgpt" {
            self.finish(
                schedule,
                ScheduleState::Refused,
                "refused",
                Some(&format!(
                    "auth mode `{account}` is not a ChatGPT subscription login; refusing to queue"
                )),
                None,
            )?;
            return Ok(());
        }
        // Files go into the text (the Codex app's block); images, if any, go with it
        // through the experimental queue API. See attach.rs.
        let attachments = self.store.attachments(&schedule.id)?;
        if let Some(unknown) = attachments.iter().find(|a| a.is_unknown()) {
            let detail = format!(
                "unsupported attachment kind `{}`; cancel and recreate this schedule with a supported version",
                unknown.kind()
            );
            self.finish(schedule, ScheduleState::Failed, "failed", Some(&detail), None)?;
            println!("[failed] {}: {detail}", short(&schedule.id));
            return Ok(());
        }
        // Opt-in: a goal Codex stopped at the usage limit stays stopped when a message
        // arrives, so the chat would run one turn and stop. Set it back to active
        // first; any other goal state is left alone. A failure here doesn't hold the
        // message back, it is only recorded.
        let goal_note = if schedule.resume_goal {
            match codex::resume_usage_limited_goal(&schedule.thread_id) {
                Ok(r) => format!("; {r}"),
                Err(e) => format!("; goal not resumed: {e:#}"),
            }
        } else {
            String::new()
        };
        let text = crate::attach::compose(&schedule.message, &attachments);
        let images: Vec<(&str, &[u8])> =
            attachments.iter().filter_map(crate::attach::Attachment::as_image).collect();
        let sent = if images.is_empty() {
            codex::queue_message(&schedule.thread_id, &text)
        } else {
            codex::queue_with_images(&schedule.thread_id, &text, &images)
        };
        match sent {
            Ok(q) => {
                let detail = format!(
                    "{}{}; app_running={app_running}; runs when Codex is open{}{goal_note}",
                    if images.is_empty() { "codex queue: " } else { "" },
                    q.stdout,
                    if app_running {
                        ""
                    } else {
                        " (Codex is closed; delivery waits for launch)"
                    }
                );
                self.store
                    .finish(&schedule.id, ScheduleState::Queued, None, q.item_id.as_deref())?;
                self.record_run(
                    schedule,
                    "queued",
                    Some(&detail),
                    q.item_id.as_deref(),
                )?;
                println!("[queued] {}: {}{goal_note}", short(&schedule.id), q.stdout);
            }
            Err(QueueError::TimedOut(msg)) => {
                self.finish(schedule, ScheduleState::Unknown, "unknown", Some(&msg), None)?;
                println!("[unknown] {}: {msg}", short(&schedule.id));
            }
            Err(QueueError::Failed(msg)) => {
                self.finish(schedule, ScheduleState::Failed, "failed", Some(&msg), None)?;
                println!("[failed] {}: {msg}", short(&schedule.id));
            }
        }
        Ok(())
    }

    fn finish(
        &self,
        schedule: &Schedule,
        state: ScheduleState,
        outcome: &str,
        detail: Option<&str>,
        queue_item_id: Option<&str>,
    ) -> Result<()> {
        self.store.finish(&schedule.id, state, detail, queue_item_id)?;
        self.record_run(schedule, outcome, detail, queue_item_id)
    }

    fn record_run(
        &self,
        schedule: &Schedule,
        outcome: &str,
        detail: Option<&str>,
        queue_item_id: Option<&str>,
    ) -> Result<()> {
        let run = Run {
            id: Uuid::new_v4().to_string(),
            schedule_id: schedule.id.clone(),
            started_at: Utc::now(),
            finished_at: Some(Utc::now()),
            outcome: outcome.to_string(),
            detail: detail.map(str::to_owned),
            created_thread_id: None,
            session_transport: None,
            queue_item_id: queue_item_id.map(str::to_owned),
        };
        self.store.insert_run(&run)
    }
}

fn target_key(s: &Schedule) -> &str {
    if s.new_session.is_some() {
        &s.id
    } else {
        &s.thread_id
    }
}

/// Assign deterministic stagger slots to due schedules.
///
/// - Chats are ordered by their earliest-created due schedule, and each chat's
///   schedules stay together in creation order, so the same chat goes back to back.
/// - Each further chat gets a slot `stagger_minutes` after the previous one.
/// - `anchor` (the latest slot already assigned, or the latest recent insertion,
///   with its chat) continues the sequence across ticks: a schedule that comes due
///   later is spaced after it, unless it is for the same chat.
/// - Schedules that already have a slot keep it. With no anchor, the first slot is
///   `now`, so a lone due schedule is never delayed.
///
/// Reorders `ready` into insertion order and returns only the new slots to persist.
fn assign_stagger_slots(
    ready: &mut Vec<Schedule>,
    now: chrono::DateTime<Utc>,
    stagger_minutes: i64,
    anchor: Option<(chrono::DateTime<Utc>, String)>,
) -> Vec<(String, chrono::DateTime<Utc>)> {
    let mut first_created = std::collections::HashMap::new();
    for s in ready.iter() {
        first_created
            .entry(target_key(s).to_owned())
            .and_modify(|t: &mut chrono::DateTime<Utc>| *t = (*t).min(s.created_at))
            .or_insert(s.created_at);
    }
    ready.sort_by(|a, b| {
        first_created[target_key(a)]
            .cmp(&first_created[target_key(b)])
            .then_with(|| target_key(a).cmp(target_key(b)))
            .then_with(|| a.created_at.cmp(&b.created_at))
    });

    let gap = chrono::Duration::minutes(stagger_minutes);
    let mut last: Option<(chrono::DateTime<Utc>, String)> = anchor;
    let mut out = Vec::new();
    for s in ready.iter_mut() {
        if let Some(existing) = s.stagger_at {
            // Already slotted in an earlier tick and now due: keep its slot.
            if last.as_ref().map_or(true, |(t, _)| existing >= *t) {
                last = Some((existing, target_key(s).to_owned()));
            }
            continue;
        }
        let slot = match &last {
            None => now,
            Some((t, thread)) if thread == target_key(s) => (*t).max(now),
            Some((t, _)) => (*t + gap).max(now),
        };
        s.stagger_at = Some(slot);
        out.push((s.id.clone(), slot));
        last = Some((slot, target_key(s).to_owned()));
    }
    out
}

fn short(id: &str) -> String {
    id.chars().take(8).collect()
}

pub fn tick_once(dry_run: bool) -> Result<usize> {
    let store = Store::open()?;
    let mut s = Scheduler::new(store, dry_run);
    s.start_sessions = false;
    s.tick()
}

pub fn run_loop(interval_secs: u64, dry_run: bool) -> Result<()> {
    // One scheduler instance so keep-awake survives ticks.
    // Wall-clock polling: monotonic timers pause across sleep; check every second.
    let store = Store::open()?;
    let mut scheduler = Scheduler::new(store, dry_run);
    let interval = chrono::Duration::seconds(interval_secs.max(1) as i64);
    // First tick immediately: gates/keep-awake/overdue schedules should not wait
    // one poll interval after start.
    let mut next = Utc::now();
    loop {
        if Utc::now() >= next {
            if let Err(e) = scheduler.tick() {
                eprintln!("[error] tick failed: {e:#}; will retry");
            }
            next = Utc::now() + interval;
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FireKind, ScheduleState};
    use chrono::Duration;

    #[test]
    fn run_once_leaves_due_new_sessions_pending() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_at(&dir.path().join("db.sqlite")).unwrap();
        let mut s = sched("ns", "", 0);
        s.fire_at = Some(Utc::now() - Duration::seconds(5));
        s.new_session = Some(crate::model::NewSession { cwd: "/w".into(), ..Default::default() });
        store.add(&s).unwrap();
        let mut scheduler = Scheduler::new(Store::open_at(&dir.path().join("db.sqlite")).unwrap(), false);
        scheduler.start_sessions = false;
        assert_eq!(scheduler.tick().unwrap(), 0);
        assert!(scheduler.jobs.is_empty());
        assert_eq!(store.list().unwrap()[0].state, ScheduleState::Pending);
    }

    fn sched(id: &str, thread: &str, created_secs: i64) -> Schedule {
        let base = Utc::now();
        Schedule {
            id: id.into(),
            thread_id: thread.into(),
            new_session: None,
            message: "m".into(),
            fire_kind: FireKind::Absolute,
            fire_at: Some(base),
            stagger_at: None,
            state: ScheduleState::Pending,
            attempts: 0,
            last_error: None,
            queue_item_id: None,
            wake_at: None,
            wake_registered: false,
            keep_awake: false,
            resume_goal: false,
            created_at: base + Duration::seconds(created_secs),
            updated_at: base,
        }
    }

    #[test]
    fn same_chat_stays_together_even_when_created_apart() {
        // Created A1, B1, A2: A's two prompts go back to back, then B.
        let now = Utc::now();
        let mut ready = vec![sched("b1", "B", 2), sched("a2", "A", 3), sched("a1", "A", 1)];
        let got = assign_stagger_slots(&mut ready, now, 2, None);
        assert_eq!(got.len(), 3);
        let order: Vec<_> = ready.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(order, vec!["a1", "a2", "b1"]);
        assert_eq!(ready[0].stagger_at, Some(now));
        assert_eq!(ready[1].stagger_at, Some(now));
        assert_eq!(ready[2].stagger_at, Some(now + Duration::minutes(2)));
    }

    #[test]
    fn lone_schedule_with_no_anchor_is_not_delayed() {
        let now = Utc::now();
        let mut one = vec![sched("a", "A", 1)];
        assign_stagger_slots(&mut one, now, 2, None);
        assert_eq!(one[0].stagger_at, Some(now));
    }

    #[test]
    fn later_due_schedule_is_spaced_after_the_anchor() {
        // B already waits for now+2 (from an earlier tick); C comes due now.
        let now = Utc::now();
        let anchor = Some((now + Duration::minutes(2), "B".to_string()));
        let mut ready = vec![sched("c", "C", 5)];
        assign_stagger_slots(&mut ready, now, 2, anchor);
        assert_eq!(ready[0].stagger_at, Some(now + Duration::minutes(4)));
    }

    #[test]
    fn recent_insertion_spaces_a_different_chat_but_not_the_same_chat() {
        let now = Utc::now();
        let inserted = now - Duration::seconds(30);
        let mut other = vec![sched("b", "B", 5)];
        assign_stagger_slots(&mut other, now, 2, Some((inserted, "A".into())));
        assert_eq!(other[0].stagger_at, Some(inserted + Duration::minutes(2)));

        let mut same = vec![sched("a2", "A", 5)];
        assign_stagger_slots(&mut same, now, 2, Some((inserted, "A".into())));
        assert_eq!(same[0].stagger_at, Some(now));
    }

    #[test]
    fn existing_slots_are_kept_and_continue_the_sequence() {
        let now = Utc::now();
        let mut b = sched("b", "B", 1);
        b.stagger_at = Some(now - Duration::seconds(5)); // due now, slotted earlier
        let mut ready = vec![b, sched("c", "C", 2)];
        let got = assign_stagger_slots(&mut ready, now, 2, None);
        assert_eq!(got.len(), 1, "only the new slot is returned");
        assert_eq!(ready[0].stagger_at, Some(now - Duration::seconds(5)));
        assert_eq!(ready[1].stagger_at, Some(now - Duration::seconds(5) + Duration::minutes(2)));
    }
}
