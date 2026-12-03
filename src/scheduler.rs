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

/// Keep-awake grace past a waiting schedule's fire time (covers a late tick).
const KEEP_AWAKE_WAIT_GRACE_SECS: i64 = 600;
/// Keep-awake grace after queueing, until Codex has picked the item up.
const KEEP_AWAKE_QUEUED_GRACE_SECS: i64 = 300;

pub struct Scheduler {
    store: Store,
    dry_run: bool,
    keep_awake: Box<dyn KeepAwake>,
}

impl Scheduler {
    pub fn new(store: Store, dry_run: bool) -> Self {
        Self {
            store,
            dry_run,
            keep_awake: platform::current().keep_awake(),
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
                        let gate = limits.gate_at(RESET_MARGIN_MIN);
                        if !self.dry_run {
                            self.store.set_fire_at(&schedule.id, gate)?;
                        }
                        println!(
                            "[{}] {}: next reset gate at {}",
                            if self.dry_run { "dry-run" } else { "gate" },
                            short(&schedule.id),
                            gate.with_timezone(&chrono::Local)
                        );
                        schedule.fire_at = Some(gate);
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
        for schedule in due {
            if schedule.fire_kind.requires_gate() {
                match self.limits_snapshot(&mut snapshot) {
                    Ok(limits) if !limits.can_fire() => {
                        let gate = limits.gate_at(RESET_MARGIN_MIN);
                        if !self.dry_run {
                            self.store.set_fire_at(&schedule.id, gate)?;
                            self.store.set_stagger_at(&schedule.id, None)?;
                        }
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
        for schedule in ready {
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
                        let gate = limits.gate_at(RESET_MARGIN_MIN);
                        if !self.dry_run {
                            self.store.set_fire_at(&schedule.id, gate)?;
                            self.store.set_stagger_at(&schedule.id, None)?;
                        }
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
            match self.deliver(&schedule) {
                Ok(()) => handled += 1,
                Err(e) => eprintln!("[error] {id}: {e:#}; will retry on the next tick"),
            }
        }
        Ok(handled)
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

        // Claim atomically: if another `run` process got here first (or the
        // schedule was canceled meanwhile), do nothing. This prevents a
        // duplicate insertion when two scheduler processes share the store.
        if !self.store.claim(&schedule.id)? {
            println!(
                "[skip] {}: already claimed by another run or canceled",
                short(&schedule.id)
            );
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
            queue_item_id: queue_item_id.map(str::to_owned),
        };
        self.store.insert_run(&run)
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
            .entry(s.thread_id.clone())
            .and_modify(|t: &mut chrono::DateTime<Utc>| *t = (*t).min(s.created_at))
            .or_insert(s.created_at);
    }
    ready.sort_by(|a, b| {
        first_created[&a.thread_id]
            .cmp(&first_created[&b.thread_id])
            .then_with(|| a.thread_id.cmp(&b.thread_id))
            .then_with(|| a.created_at.cmp(&b.created_at))
    });

    let gap = chrono::Duration::minutes(stagger_minutes);
    let mut last: Option<(chrono::DateTime<Utc>, String)> = anchor;
    let mut out = Vec::new();
    for s in ready.iter_mut() {
        if let Some(existing) = s.stagger_at {
            // Already slotted in an earlier tick and now due: keep its slot.
            if last.as_ref().map_or(true, |(t, _)| existing >= *t) {
                last = Some((existing, s.thread_id.clone()));
            }
            continue;
        }
        let slot = match &last {
            None => now,
            Some((t, thread)) if *thread == s.thread_id => (*t).max(now),
            Some((t, _)) => (*t + gap).max(now),
        };
        s.stagger_at = Some(slot);
        out.push((s.id.clone(), slot));
        last = Some((slot, s.thread_id.clone()));
    }
    out
}

fn short(id: &str) -> String {
    id.chars().take(8).collect()
}

pub fn tick_once(dry_run: bool) -> Result<usize> {
    let store = Store::open()?;
    let mut s = Scheduler::new(store, dry_run);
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

    fn sched(id: &str, thread: &str, created_secs: i64) -> Schedule {
        let base = Utc::now();
        Schedule {
            id: id.into(),
            thread_id: thread.into(),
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
